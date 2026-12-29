//! Calls between owners.

use super::*;

/// A called unit's caller, answered once the unit's run ends with what the unit did (P-058 L2); dropped unanswered, the
/// call answers that its owner ended.
pub struct CalledAnswer {
    pub(crate) call: OwnerCall,
    pub(crate) replied: Arc<orbital_core_base::sync::Mutex<super::dispatch_run::CalledOut>>,
}

impl CalledAnswer {
    /// The called unit's run ended with `driven`.
    pub(crate) fn finish(self, driven: Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>) {
        let failed = match driven {
            Err(crate::resumable::DispatchError::Kernel(error)) => Some(error),
            Err(other) => Some(other.into_kernel()),
            Ok(_) => None,
        };
        let answer = self.replied.lock().answer(failed);
        self.call.answer(answer);
    }

    /// `<trait>:<event>` of the unit called.
    pub(crate) fn what(&self) -> &str {
        self.call.callee.slot().what()
    }
}

/// Where a delivery steps (`RuntimeKernel::unit_owner_in`).
pub(in crate::kernel) enum UnitOwner {
    Send(Arc<OwnerPool>, ProcessId),
    Here,
    /// A viewer's unit on state another process owns (a keyed row's, or the program's): called there, its caller parked
    /// or waiting until it replies.
    Call(Arc<OwnerPool>, ProcessId),
}

/// The edge a dispatch nested in place would have had to call another owner for (owner 2026-11-30 night, Q2): it holds
/// its outer dispatch's turn, so it may neither call nor step the other owner's state; the dispatch fails naming it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NestedCrossing {
    pub trait_name: String,
    pub row: Option<String>,
    /// The owner it would have reached: `program` or `scheduler-<n>`.
    pub to: String,
    /// The session kernel the nested dispatch runs on: `scheduler-<n>`.
    pub from: String,
}

impl std::fmt::Display for NestedCrossing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "a dispatch nested in place on {} cannot reach trait {} row {} owned by {}: a nested dispatch holds its outer dispatch's turn and may not call another owner (EXEC-CONC-14)",
            self.from,
            self.trait_name,
            self.row.as_deref().unwrap_or(crate::process_result::RUNTIME_SINGLETON),
            self.to
        )
    }
}

/// What a called unit's run ended with: what the unit did, or why its run failed.
pub(crate) type Called = Result<super::dispatch_run::CalledReply, KernelError>;

/// Where a called unit's reply lands (P5-4).
pub(crate) type CalledSlot = super::call::CallSlot<Called>;

/// One reply a parked child of EXEC-CONC-1a waits on (P-058 L7): its store call's or its call to another owner's.
pub(crate) enum ChildWait {
    Store(super::store_park::StoreCall),
    Owner(Arc<CalledSlot>),
}

/// The calls sent counted as open until their callee's end answers or drops.
struct OpenCount(std::sync::Weak<OwnerPool>);

impl Drop for OpenCount {
    fn drop(&mut self) {
        if let Some(pool) = self.0.upgrade() {
            let mut calls = pool.calls.lock();
            calls.open = calls.open.saturating_sub(1);
        }
    }
}

/// The callee's end of a call: answered once; dropped unanswered (its owner ended, its mailbox went), it answers that.
pub(crate) struct OwnerCall {
    _open: OpenCount,
    callee: super::call::Callee<Called>,
    /// The works of the turn that sent it, and the call itself.
    pub(super) from: Origin,
}

impl OwnerCall {
    /// The two ends of a call `turn` sends: the callee's, and the slot its caller reads. `slot` is one of `pool`'s open
    /// calls from here on.
    pub(super) fn new(slot: CalledSlot, pool: &Arc<OwnerPool>, turn: &crate::kernel::Turn<'_>) -> (Self, Arc<CalledSlot>) {
        let (slot, call) = slot.asked_by(turn.running_process());
        let from = turn.origin().also(call);
        let slot = pool.calls_open.open(slot);
        let callee = super::call::Callee::new(
            Arc::clone(&slot),
            "the owner ended before it stepped the unit it was called for",
            "the owner's step of the unit it was called for panicked; the message was dropped",
        );
        (OwnerCall { _open: OpenCount(Arc::downgrade(pool)), callee, from }, slot)
    }

    pub(crate) fn answer(self, reply: Called) {
        let OwnerCall { _open, callee, .. } = self;
        drop(_open);
        callee.answer(Ok(reply));
    }

    pub(super) fn refuse(self, error: KernelError) {
        self.answer(Err(error));
    }

    /// End the call for `down`: the unit was not stepped.
    pub(super) fn end(self, down: super::call::Down) {
        let OwnerCall { _open, callee, .. } = self;
        drop(_open);
        callee.answer(Err(down));
    }
}

/// The caller's end of a call it sent: read once its slot has landed, kept in the caller's worklist while its dispatch is parked
/// (P5-4). Counted as a caller waiting until it is waited out or dropped.
pub(crate) struct PendingCall {
    pub(super) slot: Arc<CalledSlot>,
    pub(super) pool: std::sync::Weak<OwnerPool>,
}

impl PendingCall {
    pub(crate) fn slot(&self) -> &Arc<CalledSlot> {
        &self.slot
    }

    /// The reply of a call already landed; never waits.
    pub(crate) fn landed(self) -> Result<super::dispatch_run::CalledReply, super::dispatch_run::Fault> {
        use super::dispatch_run::Fault;
        match self.slot.take() {
            Some(Ok(called)) => called.map_err(Fault::Kernel),
            Some(Err(down)) => Err(Fault::Down(down)),
            None => Err(Fault::Kernel(KernelError::Internal("an owner call was read before it landed".into()))),
        }
    }
}

impl Drop for PendingCall {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.upgrade() {
            let mut calls = pool.calls.lock();
            calls.waiting = calls.waiting.saturating_sub(1);
        }
    }
}

/// The calls sent and not yet answered, and the callers waiting on one.
#[derive(Default)]
pub(super) struct CallCounts {
    pub(super) open: usize,
    pub(super) waiting: usize,
}

impl OwnerPool {
    /// Whether `turn` is running a step at place `to`.
    pub(super) fn inside_unit_of(&self, turn: &crate::kernel::Turn<'_>, to: Option<usize>) -> bool {
        turn.inside_unit() && turn.owner_index() == to
    }

    /// Whether `turn` is running a step at a scheduler place.
    pub(super) fn inside_unit_of_a_scheduler(&self, turn: &crate::kernel::Turn<'_>) -> bool {
        turn.inside_unit() && turn.owner_index().is_some()
    }

    /// The store call a called unit parked on `owner` holding `trait_name`'s instance `row` waits on, when work of
    /// `origin` serves that call: reaching the instance it waits on its own waiter (P-058 L2, cycle 4).
    fn instance_waits_on_this_store_call(&self, origin: &Origin, owner: &ProcessId, trait_name: &str, row: &str) -> Option<String> {
        let owner_name = self.row_owner(trait_name);
        self.procs
            .with(owner, |proc| proc.instances.iter().find(|held| *held.trait_name == *owner_name && held.row == row).and_then(|held| held.waits_on.as_ref().map(|call| call.key().to_string())))
            .flatten()
            .filter(|frame| origin.part_of(&Work::Frame(Arc::from(frame.as_str()))))
    }
}

impl RuntimeKernel {
    /// Whether `trait_name`'s rows are owners a scheduler runs: a keyed trait mounted on a server endpoint (`boot`,
    /// `http`, `stdio`), so one instance per row for the program's life.
    pub(in crate::kernel) fn scheduled_rows(&self, trait_name: &str) -> bool {
        self.program().row_process_traits.contains(trait_name)
    }

    /// The refusal of a nested dispatch's unit on `owner`'s state, stepped from `from`; `inside` when the thread runs a
    /// step on the callee's kernel under an outer dispatch.
    fn refused_nested(trait_name: &str, row: Option<&str>, owner: &ProcessId, from: Option<usize>, inside: bool) -> KernelError {
        let edge = NestedCrossing { trait_name: trait_name.to_string(), row: row.map(str::to_string), to: owner.spelled(), from: owner_label(from) };
        tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, edge = %edge, inside, "owner:nested-crossing-refused");
        KernelError::NestedCrossing(edge)
    }

    /// The calls sent to row kernels and not yet answered, and the callers waiting on one.
    pub(crate) fn owner_call_counts(&self) -> (usize, usize) {
        let calls = self.owners.calls.lock();
        (calls.open, calls.waiting)
    }

    /// The kernel that owns `site`'s row: a scheduler for a program-wide row once a pool serves the program, else this one.
    pub(crate) fn owner_of_site(&self, trait_name: &str, row: &str) -> ProcessId {
        if row == crate::process_result::RUNTIME_SINGLETON || !self.scheduled_rows(trait_name) {
            return ProcessId::Program;
        }
        self.owner_pool().row_id(trait_name, row)
    }

    /// Whether `trait_name`'s instance `row` is the program's side: a boot trait's every instance, and a row that is a
    /// process of its own (EXEC-DIST-9).
    pub(in crate::kernel) fn program_side(&self, trait_name: &str, row: &str) -> bool {
        self.program_wide(trait_name) || self.a_scheduled_row(trait_name, row)
    }

    /// [`Self::program_side`] for a delivery whose row is not yet resolved from its key.
    pub(in crate::kernel) fn program_side_trait(&self, trait_name: &str) -> bool {
        self.program_wide(trait_name) || self.scheduled_rows(trait_name)
    }

    /// Whether `trait_name`'s rows are processes of their own that a route page shows: listed on a page, and on no
    /// protocol endpoint.
    pub(in crate::kernel) fn a_shown_row_trait(&self, trait_name: &str) -> bool {
        let program = self.program();
        self.scheduled_rows(trait_name) && program.page_listed_traits.contains(trait_name) && !program.server_endpoint_traits.contains(trait_name)
    }

    /// [`Self::a_shown_row_trait`] for one row of it.
    pub(in crate::kernel) fn a_shown_row(&self, trait_name: &str, row: &str) -> bool {
        self.a_scheduled_row(trait_name, row) && self.a_shown_row_trait(trait_name)
    }

    /// The session whose record holds `trait_name`'s instance `row` for a step in `session`: none for a program-owned
    /// trait or a scheduled row, which are one instance for every session.
    pub(in crate::kernel) fn record_session<'s>(&self, trait_name: &str, row: &str, session: Option<&'s str>) -> Option<&'s str> {
        session.filter(|_| {
            !self.program_wide(trait_name) && self.owner_class(trait_name) != OwnerClass::Shared && self.owner_of_site(trait_name, row) == ProcessId::Program
        })
    }

    /// A row trait's instance that is no process of its own (`stepOwner row` with no `per`, a route page's singleton or
    /// `[identity]` row, a browser's copy): its record is the stepping session's.
    fn unplaced_row(&self, trait_name: &str, row: &str) -> bool {
        self.owner_class(trait_name) == OwnerClass::Row
            && !self.a_scheduled_row(trait_name, row)
            && !(self.program().listeners.is_keyed(trait_name) && self.program().server_endpoint_traits.contains(trait_name))
    }

    /// Whether `trait_name`'s instance `row` is a scheduled row: a process of its own, whose record holds all it keeps.
    pub(in crate::kernel) fn a_scheduled_row(&self, trait_name: &str, row: &str) -> bool {
        !row.is_empty() && row != crate::process_result::RUNTIME_SINGLETON && self.scheduled_rows(trait_name)
    }

    /// `read` over the process whose record holds `trait_name`'s instance `row` for a step on a thread in
    /// `thread_session`: a held store call's frame, else the instance's owner ([`Self::owner_of_instance`], borrowed).
    pub(in crate::kernel) fn with_instance_record<R>(&self, trait_name: &str, row: &str, thread_session: Option<&str>, read: impl FnOnce(crate::kernel::process::ProcessRef<'_>) -> R) -> Option<R> {
        use crate::kernel::process::ProcessRef;
        if self.records.holds(ProcessRef::StoreCall(row)) {
            return Some(read(ProcessRef::StoreCall(row)));
        }
        let unplaced = self.unplaced_row(trait_name, row);
        if self.a_scheduled_row(trait_name, row) || (unplaced && thread_session.is_none() && self.is_keyed_row(trait_name, row)) {
            return Some(read(ProcessRef::Row(&self.row_owner(trait_name), row)));
        }
        let session = thread_session.filter(|_| unplaced || self.a_sessions_instance(trait_name, row));
        let key = crate::kernel::dispatch_scope::table_key(session)?;
        Some(match ProcessRef::of(&key) {
            ProcessRef::Session(session) if !unplaced => read(ProcessRef::Part(session, &self.row_owner(trait_name))),
            record => read(record),
        })
    }

    /// The process that owns `trait_name`'s instance on `row`: a held store call's frame, else a scheduled row's own,
    /// `session`'s for a trait with one instance per session, else the program's. `session` is the one whose record holds
    /// the instance (the step's own), never the asker's.
    pub(crate) fn owner_of_instance(&self, trait_name: &str, row: &str, session: Option<&str>) -> ProcessId {
        if self.records.holds(super::process::ProcessRef::StoreCall(row)) {
            return ProcessId::store_call(row);
        }
        match session {
            Some(session) if self.a_sessions_instance(trait_name, row) => ProcessId::Part(Arc::from(session), self.row_owner(trait_name)),
            _ => self.owner_of_site(trait_name, row),
        }
    }

    /// The process `viewer`'s turn is held in and entered by, for a step of `instance` `(trait, row)`: the instance's own
    /// when [`Self::owner_of_instance`] names one of the viewer's, else the viewer's session, which calls the owner.
    pub(crate) fn viewer_process(&self, instance: Option<(&str, &str)>, viewer: &str) -> ProcessId {
        match instance.map(|(trait_name, row)| self.owner_of_instance(trait_name, row, Some(viewer))) {
            Some(owner @ ProcessId::Part(..)) => owner,
            _ => ProcessId::viewer(viewer),
        }
    }

    /// Whether `trait_name`'s instance on `row` is its stepping session's own: a trait with one instance per session,
    /// on no scheduled row. The half of [`Self::owner_of_instance`] that needs no session named.
    pub(crate) fn a_sessions_instance(&self, trait_name: &str, row: &str) -> bool {
        self.owner_class(trait_name) == OwnerClass::Session && matches!(self.owner_of_site(trait_name, row), ProcessId::Program)
    }
}

impl crate::kernel::Turn<'_> {
    /// Whether the message this turn runs on kernel `on` is for no row of that kernel, or for `trait_name`'s row `row`.
    fn runs_row(&self, pool: &OwnerPool, on: Option<usize>, trait_name: &str, row: &str) -> bool {
        match self.mailbox().filter(|mailbox| mailbox.pool == pool.id() && mailbox.to == on).map(|mailbox| &mailbox.process) {
            Some(ProcessId::Row(own_owner, own_row)) => *own_owner == pool.row_owner(trait_name) && **own_row == *row,
            _ => true,
        }
    }

    /// Whether someone waits on the cascade this thread runs, so a delivery to another owner in it steps here under that
    /// owner's turn instead of being sent: everything but detached work (an owner's message, a completion no viewer and
    /// no awaiting dispatch asked for), whose cascade nobody reads.
    pub(in crate::kernel) fn viewer_waits(&self) -> bool {
        !self.thread_detached()
    }

    /// Where a delivery to `trait_name` on `row` steps (EXEC-CONC-11, EXEC-CONC-14): sent to another process when nobody waits on this
    /// cascade, called there from a unit a viewer waits on, refused from a dispatch nested in place or a caller that runs
    /// a step on the callee's kernel and does not park, else here, in the process that owns the state. A crossing between processes is
    /// a message, never a step of another process's state in place.
    #[cfg(test)]
    pub(in crate::kernel) fn unit_owner(&self, trait_name: &str, row: Option<&str>) -> Result<UnitOwner, KernelError> {
        self.unit_owner_in(trait_name, row, false, self.thread_session().as_deref())
    }

    /// Where a unit's delivery steps, for a unit of a drive that parks on a call it makes (`parks`): a call parks its caller,
    /// so the callee may need the thread the caller holds. `in_session`: the unit steps in a viewer's session, as its run's
    /// context fixed it.
    pub(in crate::kernel) fn unit_owner_in(&self, trait_name: &str, row: Option<&str>, parks: bool, session: Option<&str>) -> Result<UnitOwner, KernelError> {
        let pool = self.kernel().owner_pool();
        // A store call's work reaches every other owner by a call, the Program included (G-ORBITAL-CORE-339).
        let store_call_work = self.mailbox().is_some_and(|mailbox| mailbox.process.is_store_call());
        let here = if store_call_work { None } else { self.owner_index() };
        let row_name = row.unwrap_or(crate::process_result::RUNTIME_SINGLETON);
        // A turn of no process (a host's own thread) has no mailbox to cross from; every process, the program included, does.
        let owner = self.kernel().owner_of_instance(trait_name, row_name, session.filter(|_| self.acting().is_some()));
        // A store call's frame is a process (EXEC-STORE-4): its own message steps it, every other one sends or calls it,
        // whatever scheduler the two share.
        if owner.is_store_call() {
            if self.mailbox().is_some_and(|mailbox| mailbox.pool == pool.id() && mailbox.process == owner) {
                return Ok(UnitOwner::Here);
            }
            return self.crossing(pool, trait_name, row, owner, parks, store_call_work);
        }
        if store_call_work {
            return self.crossing(pool, trait_name, row, owner, parks, true);
        }
        // A session's trait is a process of its own: its own message steps it, whatever scheduler its session's other
        // traits share with it.
        if matches!(owner, ProcessId::Part(..)) {
            if self.running_in_pool().is_some_and(|running| running == owner) {
                return Ok(UnitOwner::Here);
            }
            return self.crossing(pool, trait_name, row, owner, parks, false);
        }
        if pool.place_of(&owner) != here {
            return self.crossing(pool, trait_name, row, owner, parks, false);
        }
        // A row is a process of its own (P-058 L6): its message's other rows, siblings on the same kernel, are other
        // processes, reached by a message.
        if row.is_some_and(|row| row != crate::process_result::RUNTIME_SINGLETON) && self.kernel().scheduled_rows(trait_name) && !self.runs_row(pool, self.owner_index(), trait_name, row_name) {
            return self.crossing(pool, trait_name, row, owner, parks, false);
        }
        Ok(UnitOwner::Here)
    }

    /// A unit on another process's state: sent when nobody waits on this cascade, else called. A dispatch nested in place
    /// holds its outer dispatch's turn and may not call; a caller that runs a step on the callee's kernel and does not park
    /// would wait on itself: each is refused, naming the edge (owner 2026-12-01).
    fn crossing(&self, pool: &Arc<OwnerPool>, trait_name: &str, row: Option<&str>, owner: ProcessId, parks: bool, store_call_work: bool) -> Result<UnitOwner, KernelError> {
        if !store_call_work && !self.viewer_waits() {
            return Ok(UnitOwner::Send(Arc::clone(pool), owner));
        }
        // Work that reaches the instance a called unit parked on the store call it serves holds would wait on its own
        // waiter, or step the state that unit replays (P-058 L2, cycle 4): refused, naming the store edge.
        if let Some(frame) = pool.instance_waits_on_this_store_call(&self.origin(), &owner, trait_name, row.unwrap_or(crate::process_result::RUNTIME_SINGLETON)) {
            let from = if store_call_work { format!("store ask {frame}'s frame") } else { format!("work serving store ask {frame}") };
            let edge = NestedCrossing { trait_name: trait_name.to_string(), row: row.map(str::to_string), to: format!("{} (a unit parked on store ask {frame} holds it)", owner.spelled()), from };
            tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, edge = %edge, "owner:nested-crossing-refused");
            return Err(KernelError::NestedCrossing(edge));
        }
        if self.nested_here() {
            return Err(RuntimeKernel::refused_nested(trait_name, row, &owner, self.owner_index(), false));
        }
        if pool.inside_unit_of(self, pool.place_of(&owner)) && !parks {
            return Err(RuntimeKernel::refused_nested(trait_name, row, &owner, self.owner_index(), true));
        }
        Ok(UnitOwner::Call(Arc::clone(pool), owner))
    }

    /// Send `unit` to owner `to` (a row kernel, or the program's kernel for `None`); its reply lands in the pending call.
    /// A caller that waits on it in place keeps its thread meanwhile (owner 2026-11-30 night): the callee never calls, so it
    /// never needs that thread. A parked caller gives its thread up (P5-4).
    pub(in crate::kernel) fn send_call(&self, pool: &Arc<OwnerPool>, to: ProcessId, unit: super::dispatch_run::CalledUnit) -> PendingCall {
        let what = format!("{}:{}", unit.trait_name(), unit.event());
        let landing = self.call_landing(|| what.clone());
        pool.calls.lock().open += 1;
        let (call, slot) = OwnerCall::new(CalledSlot::new(what, landing).tokened(unit.token()), pool, self);
        tracing::trace!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name = %unit.trait_name(), event = %unit.event(), to = %to.spelled(), from = ?self.owner_index(), "owner:call");
        // Judged and put under one lock, as a dispatch is.
        match pool.deposit(&to, OwnerMessage::Call(Box::new(unit), call), Deposit::Bounded) {
            Ok(true) => pool.start(to),
            Ok(false) => {}
            Err(turned) => {
                let (message, why) = *turned;
                pool.turn_away(&to, message, why);
            }
        }
        pool.calls.lock().waiting += 1;
        PendingCall { slot, pool: Arc::downgrade(pool) }
    }

    /// Whether a unit of a dispatch driven here that must call another owner parks instead of waiting (P5-4): the drive
    /// may park ([`Self::parks_here`]).
    pub(crate) fn calls_park_here(&self) -> bool {
        self.parks_here()
    }
}
