//! Who owns each trait's state, and which `listens` edges cross owners (P-057 Phase 4, the owners fact). An owner is
//! the unit Erlang calls a process: a viewer's session, the program's one shared instance (a `boot` trait or a store
//! driver), or a keyed row (EXEC-STEP-1a). A delivery along an edge that crosses owners is a message from one owner to
//! another; one that stays inside an owner is that owner's own work. Both kernels read this fact from
//! `program/inputs { owners: true }` and never derive it again.

use super::*;
use std::collections::BTreeMap;

/// The class of owner a trait's state belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerClass {
    /// One instance per viewer's session.
    Session,
    /// One program-wide instance: a `boot` trait, or a trait of a store driver's orbital.
    Shared,
    /// One owner per row: deliveries reach it by a `per` key.
    Row,
}

impl OwnerClass {
    pub fn as_str(self) -> &'static str {
        match self {
            OwnerClass::Session => "session",
            OwnerClass::Shared => "shared",
            OwnerClass::Row => "row",
        }
    }
}

impl RuntimeKernel {
    /// The owner class of `trait_name`'s state. A keyed trait is a row owner wherever it is mounted.
    pub fn owner_class(&self, trait_name: &str) -> OwnerClass {
        if self.listener_manager.is_keyed(trait_name) {
            OwnerClass::Row
        } else if self.program_wide(trait_name) || self.orbital_of_trait(trait_name).is_some_and(|orbital| self.io.is_store_driver(&orbital)) {
            OwnerClass::Shared
        } else {
            OwnerClass::Session
        }
    }

    /// `{ traits: [{ trait, owner }], edges: [{ event, from?, to, triggers, keyed, crossing }] }`, each list in name
    /// order. An edge crosses owners when it is keyed (its target is a row, an owner of its own), when its target's
    /// owner class differs from its source's, or when it names no source trait and its target is not a session
    /// trait (any emitter may reach that shared owner).
    pub fn owners_fact(&self) -> Value {
        let mut names: Vec<String> = self.registry.trait_definitions.read().keys().cloned().collect();
        names.sort();
        let traits: Vec<Value> = names
            .iter()
            .map(|name| {
                Value::object(ValueMap::from_iter([
                    ("trait".into(), Value::string(name.clone())),
                    ("owner".into(), Value::string(self.owner_class(name).as_str())),
                ]))
            })
            .collect();
        let mut edges: Vec<(String, String, String, String, bool, bool)> = Vec::new();
        for (target, listeners) in self.listener_manager.all_listeners() {
            let to = self.owner_class(&target);
            for listener in listeners {
                let from_trait = match &listener.source {
                    Some(orbital_core_base::schema::types::ListenSource::Trait { trait_name, .. })
                    | Some(orbital_core_base::schema::types::ListenSource::Orbital { trait_name, .. }) => Some(trait_name.clone()),
                    _ => None,
                };
                let keyed = listener.key.is_some();
                let crossing = keyed
                    || match &from_trait {
                        Some(source) => self.owner_class(source) != to,
                        None => to != OwnerClass::Session,
                    };
                edges.push((listener.event_pattern.clone(), from_trait.unwrap_or_default(), target.clone(), listener.triggers.clone(), keyed, crossing));
            }
        }
        edges.sort();
        let edges: Vec<Value> = edges
            .into_iter()
            .map(|(event, from, to, triggers, keyed, crossing)| {
                let mut edge = ValueMap::default();
                edge.insert("event".into(), Value::string(event));
                if !from.is_empty() {
                    edge.insert("from".into(), Value::string(from));
                }
                edge.insert("to".into(), Value::string(to));
                edge.insert("triggers".into(), Value::string(triggers));
                edge.insert("keyed".into(), Value::Bool(keyed));
                edge.insert("crossing".into(), Value::Bool(crossing));
                Value::object(edge)
            })
            .collect();
        Value::object(ValueMap::from_iter([("traits".into(), Value::array(traits)), ("edges".into(), Value::array(edges))]))
    }

    /// Each outcome's `(owner class, crossing)` in one dispatch's outcomes (EXEC-CONC-10), as both kernels report them:
    /// a session's traits are one owner, a row of a keyed trait is its own, any other trait is its own; a step crosses
    /// when its owner is not the one the dispatch's first step ran on.
    pub fn outcome_owners(&self, outcomes: &[(String, crate::process_result::ProcessEventResult)]) -> Vec<(&'static str, bool)> {
        let owner = |trait_name: &str, result: &crate::process_result::ProcessEventResult| {
            let class = self.owner_class(trait_name);
            let row = crate::process_result::public_entity_id(&result.entity_id);
            let id = match class {
                OwnerClass::Session => "session".to_string(),
                OwnerClass::Row if !row.is_empty() && row != crate::process_result::RUNTIME_SINGLETON => format!("{trait_name}#{row}"),
                _ => trait_name.to_string(),
            };
            (class.as_str(), id)
        };
        let first = outcomes.first().map(|(trait_name, result)| owner(trait_name, result).1);
        outcomes
            .iter()
            .map(|(trait_name, result)| {
                let (class, id) = owner(trait_name, result);
                (class, first.as_ref().is_some_and(|first| *first != id))
            })
            .collect()
    }
}

/// What one owner sends another (EXEC-CONC-10): deliveries along crossing edges, in the order the sender made them,
/// or a tick's firing on rows the receiver owns.
pub(crate) enum OwnerMessage {
    Deliver(VecDeque<CascadeItem>),
    Tick { trait_name: String, tick: String, rows: Vec<(String, String)> },
}

/// Where a delivery steps ([`RuntimeKernel::unit_owner`]).
pub(super) enum UnitOwner {
    Send(Arc<OwnerPool>, Option<usize>),
    Here(Option<super::lane::LaneGuard>),
}

/// Runs a message's dispatch to its end with the host's answers: the host's completion sink, which already keeps the
/// book of keyed asks a dispatch defers and reports what a dispatch it ran did.
pub trait OwnerRunner: Send + Sync {
    fn run_owned(&self, kernel: &RuntimeKernel, first: (&str, &str, &str), progress: crate::resumable::Progress<crate::resumable::DispatchOutcomes>);
}

thread_local! {
    static DETACHED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run detached work on this thread until the guard drops: its deliveries to other owners are sent, not awaited.
pub struct DetachedScope(bool);

impl DetachedScope {
    pub fn enter() -> Self {
        DetachedScope(DETACHED.with(|d| d.replace(true)))
    }
}

impl Drop for DetachedScope {
    fn drop(&mut self) {
        let outer = self.0;
        DETACHED.with(|d| d.set(outer));
    }
}

/// One owner's mailbox: messages in arrival order, drained by one worker at a time.
#[derive(Default)]
struct Mailbox {
    queue: orbital_core_base::sync::Mutex<(VecDeque<OwnerMessage>, bool)>,
}

/// The scheduler kernels that run program-wide rows (EXEC-CONC-10), one mailbox each and one for the program's own
/// kernel. A row is pinned to one scheduler by its trait and key, so its deliveries stay FIFO and only that scheduler
/// ever steps it.
pub(crate) struct OwnerPool {
    schedulers: Vec<Arc<RuntimeKernel>>,
    /// Each scheduler's row turn, apart from its lane: a unit on one of its rows holds it for that unit only, so a
    /// viewer's dispatch, which holds its own scheduler's lane throughout, never waits on another viewer's lane.
    row_lanes: Vec<Arc<super::lane::DispatchLane>>,
    mailboxes: Vec<Mailbox>,
    program_mailbox: Mailbox,
    program: std::sync::Weak<RuntimeKernel>,
    runner: std::sync::Weak<dyn OwnerRunner>,
}

/// How many schedulers run program-wide rows: one per core the program kernel does not already hold, at least one.
fn scheduler_count() -> usize {
    std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(2, 9) - 1
}

impl OwnerPool {
    fn session_scheduler(&self, session: &str) -> usize {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        "session".hash(&mut hasher);
        session.hash(&mut hasher);
        (hasher.finish() % self.schedulers.len() as u64) as usize
    }

    fn scheduler_of(&self, trait_name: &str, row: &str) -> usize {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        trait_name.hash(&mut hasher);
        row.hash(&mut hasher);
        (hasher.finish() % self.schedulers.len() as u64) as usize
    }

    fn mailbox(&self, to: Option<usize>) -> &Mailbox {
        match to {
            Some(index) => &self.mailboxes[index],
            None => &self.program_mailbox,
        }
    }

    fn kernel(&self, to: Option<usize>) -> Option<Arc<RuntimeKernel>> {
        match to {
            Some(index) => self.schedulers.get(index).cloned(),
            None => self.program.upgrade(),
        }
    }

    /// Hold `to`'s turn: no other dispatch steps that owner's state until the guard drops. A scheduler's turn is its
    /// row turn (every delivery another kernel hands it is to a row); the program's is its lane.
    pub(crate) fn owner_turn(&self, to: Option<usize>) -> Result<super::lane::LaneGuard, KernelError> {
        match to {
            Some(index) => self.row_lanes.get(index).ok_or_else(|| KernelError::Internal("an owner kernel ended".to_string()))?.enter(None),
            None => self.kernel(None).ok_or_else(|| KernelError::Internal("an owner kernel ended".to_string()))?.lane.enter(None),
        }
    }

    pub(crate) fn send(self: &Arc<Self>, to: Option<usize>, message: OwnerMessage) {
        tracing::trace!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, to = ?to, "owner message");
        let start = {
            let mut held = self.mailbox(to).queue.lock();
            held.0.push_back(message);
            !std::mem::replace(&mut held.1, true)
        };
        if start {
            #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
            {
                let pool = Arc::clone(self);
                let drained = crate::os_host::workers::Workers::shared().submit(move || pool.drain(to));
                if let Err(error) = drained {
                    tracing::error!(error = %error, "no worker could take an owner's mailbox; its messages wait for the next send");
                    self.mailbox(to).queue.lock().1 = false;
                }
            }
            // A host with no threads serves no owners ([`RuntimeKernel::serve_owners`]); were one to, it drains here.
            #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
            self.drain(to);
        }
    }

    /// Whether any owner has messages waiting or one running, or a scheduler is running a dispatch it was handed
    /// directly (a completion of its row's ask): the program has work no open call shows.
    fn busy(&self) -> bool {
        std::iter::once(&self.program_mailbox).chain(self.mailboxes.iter()).any(|mailbox| {
            let held = mailbox.queue.lock();
            held.1 || !held.0.is_empty()
        }) || self.schedulers.iter().chain(self.program.upgrade().as_ref()).any(|kernel| kernel.lane.running())
            || self.row_lanes.iter().any(|lane| lane.running())
    }

    fn drain(&self, to: Option<usize>) {
        loop {
            let next = {
                let mut held = self.mailbox(to).queue.lock();
                match held.0.pop_front() {
                    Some(message) => message,
                    None => {
                        held.1 = false;
                        return;
                    }
                }
            };
            let (Some(kernel), Some(runner)) = (self.kernel(to), self.runner.upgrade()) else { continue };
            let _detached = DetachedScope::enter();
            let started = match next {
                OwnerMessage::Deliver(items) => {
                    let first = items.front().map(|item| (item.trait_name.clone(), item.row.clone().unwrap_or_default(), item.event.clone())).unwrap_or_default();
                    (first, kernel.start_crossing(items))
                }
                OwnerMessage::Tick { trait_name, tick, rows } => {
                    let first = (trait_name.clone(), rows.first().map(|r| r.1.clone()).unwrap_or_default(), orbital_core_base::bus_event::tick_event_key(&tick));
                    let started = kernel.start_tick_rows(&trait_name, &tick, &rows);
                    (first, started)
                }
            };
            match started {
                ((trait_name, row, event), Ok(progress)) => runner.run_owned(&kernel, (&trait_name, &row, &event), progress),
                ((trait_name, _, event), Err(error)) => tracing::error!(trait_name, event, error = %error, "an owner could not start a message it was sent"),
            }
        }
    }
}

impl RuntimeKernel {
    /// Hand program-wide rows to scheduler kernels from now on, their dispatches run by `runner` (EXEC-CONC-10). The
    /// schedulers are made the first time a row needs one.
    pub fn serve_owners(self: &Arc<Self>, runner: std::sync::Weak<dyn OwnerRunner>) {
        *self.owner_runner.write() = Some(runner);
        *self.self_ref.write() = Some(Arc::downgrade(self));
    }

    /// What each owner's turns have cost (EXEC-CONC-10): the program kernel's, each scheduler's and each scheduler's row
    /// turn, for the host's report.
    pub(crate) fn turn_stats(&self) -> Vec<(String, super::lane::TurnStats)> {
        let mut out = vec![("program".to_string(), self.lane.turn_stats())];
        if let Some(pool) = self.live_owner_pool() {
            for (index, scheduler) in pool.schedulers.iter().enumerate() {
                out.push((format!("scheduler-{index}"), scheduler.lane.turn_stats()));
            }
            for (index, lane) in pool.row_lanes.iter().enumerate() {
                out.push((format!("rows-{index}"), lane.turn_stats()));
            }
        }
        out
    }

    /// The steps each owner kernel ran, by trait and event: (owner, trait, event, count, wall nanoseconds).
    pub(crate) fn step_costs(&self) -> Vec<(String, String, String, u64, u64)> {
        let pool = self.live_owner_pool();
        let mut kernels: Vec<(String, &RuntimeKernel)> = vec![("program".to_string(), self)];
        if let Some(pool) = &pool {
            for (index, scheduler) in pool.schedulers.iter().enumerate() {
                kernels.push((format!("scheduler-{index}"), scheduler.as_ref()));
            }
        }
        let mut out = Vec::new();
        for (owner, kernel) in kernels {
            for ((trait_name, event), (count, ns)) in kernel.step_costs.lock().iter() {
                out.push((owner.clone(), trait_name.clone(), event.clone(), *count, *ns));
            }
        }
        out.sort_by(|a, b| b.4.cmp(&a.4));
        out
    }

    /// Whether an owner kernel has a message waiting or running (EXEC-CONC-10): a host that ends a program once it is
    /// idle counts this as work in flight, as it counts an open call.
    pub fn owner_work_in_flight(&self) -> bool {
        self.live_owner_pool().is_some_and(|pool| pool.busy())
    }

    fn live_owner_pool(&self) -> Option<Arc<OwnerPool>> {
        self.owners.get().and_then(std::sync::Weak::upgrade)
    }

    fn owner_pool(&self) -> Option<Arc<OwnerPool>> {
        if let Some(pool) = self.live_owner_pool() {
            return Some(pool);
        }
        if self.owner_index.is_some() {
            return None;
        }
        let runner = self.owner_runner.read().clone()?;
        let program = self.self_ref.read().clone()?;
        let count = scheduler_count();
        let schedulers = (0..count)
            .map(|index| Arc::new(Self::assemble(self.effect_executor.environment(), Arc::clone(&self.entity_source), self.config.clone(), Some(self), Some(index))))
            .collect();
        let pool = Arc::new(OwnerPool { schedulers, row_lanes: (0..count).map(|_| Arc::default()).collect(), mailboxes: (0..count).map(|_| Mailbox::default()).collect(), program_mailbox: Mailbox::default(), program, runner });
        tracing::debug!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, schedulers = count, "program-wide rows run on owner kernels (EXEC-CONC-10)");
        let _ = self.owners_held.set(pool);
        let pool = self.owners_held.get()?;
        let _ = self.owners.set(Arc::downgrade(pool));
        Some(Arc::clone(pool))
    }

    /// Whether someone waits on the cascade this thread runs, so a delivery to another owner in it steps here under that
    /// owner's turn instead of being sent: everything but detached work (an owner's message, a completion no viewer and
    /// no awaiting dispatch asked for), whose cascade nobody reads.
    pub(super) fn viewer_waits(&self) -> bool {
        !DETACHED.with(std::cell::Cell::get)
    }

    /// Whether `trait_name`'s rows are owners a scheduler runs: a keyed trait mounted on a server endpoint (`boot`,
    /// `http`, `stdio`), so one instance per row for the program's life.
    fn scheduled_rows(&self, trait_name: &str) -> bool {
        self.listener_manager.is_keyed(trait_name) && self.registry.server_endpoint_traits.read().contains(trait_name)
    }

    /// The owner of `trait_name`'s state on `row` as stepped from this thread: a program-wide row's scheduler, the
    /// session's scheduler for a trait with one instance per session while a session is entered, else the program's
    /// kernel (`None`).
    fn owner_of(&self, pool: &OwnerPool, trait_name: &str, row: Option<&str>) -> Option<usize> {
        if let Some(row) = row.filter(|row| *row != crate::process_result::RUNTIME_SINGLETON && self.scheduled_rows(trait_name)) {
            return Some(pool.scheduler_of(trait_name, row));
        }
        if self.owner_class(trait_name) == OwnerClass::Session && self.owner_index.is_some() && self.thread_session().is_some() {
            return self.owner_index;
        }
        None
    }


    /// Where a delivery to `trait_name` on `row` steps (EXEC-CONC-10): sent to another owner when nobody waits on this
    /// cascade, else here holding the turn its owner's state needs for the unit. Turns are taken in one order only:
    /// a viewer's scheduler lane (held for its whole dispatch), then the program's lane, then a row turn (held for one
    /// unit, never with another), so no two dispatches wait on each other.
    pub(super) fn unit_owner(&self, trait_name: &str, row: Option<&str>) -> Result<UnitOwner, KernelError> {
        let Some(pool) = self.owner_pool() else { return Ok(UnitOwner::Here(None)) };
        // A store ask's frame is the asking dispatch's own leg (EXEC-STORE-4): no other owner holds it.
        if row.is_some_and(|row| self.store_ask_frames.read().contains(row)) {
            return Ok(UnitOwner::Here(None));
        }
        let owner = self.owner_of(&pool, trait_name, row);
        if owner != self.owner_index {
            if !self.viewer_waits() {
                return Ok(UnitOwner::Send(pool, owner));
            }
            return Ok(UnitOwner::Here(Some(pool.owner_turn(owner)?)));
        }
        let own_row = row.is_some_and(|row| row != crate::process_result::RUNTIME_SINGLETON) && self.scheduled_rows(trait_name);
        match owner {
            Some(index) if own_row => Ok(UnitOwner::Here(Some(pool.owner_turn(Some(index))?))),
            _ => Ok(UnitOwner::Here(None)),
        }
    }

    /// The scheduler a dispatch with a viewer runs on, when this is the program's kernel and a pool serves it
    /// (EXEC-CONC-10): the session this thread entered, else the viewer that asked for the program-session step it
    /// runs. A viewer's whole dispatch runs there, its program-wide units holding the program's turn, so the program's
    /// kernel never steps a session's instances and never waits on a session.
    pub(crate) fn session_owner(&self) -> Option<Arc<RuntimeKernel>> {
        if self.owner_index.is_some() {
            return None;
        }
        let viewer = self.thread_session().or_else(|| self.thread_asker())?;
        self.viewer_owner(&viewer)
    }

    /// The scheduler `viewer`'s dispatches run on, once a pool serves this program.
    pub fn viewer_owner(&self, viewer: &str) -> Option<Arc<RuntimeKernel>> {
        let pool = self.owner_pool()?;
        Some(Arc::clone(&pool.schedulers[pool.session_scheduler(viewer)]))
    }

    /// `progress` of a dispatch `owner` runs, tagged so that resuming it on any kernel resumes it there.
    pub(crate) fn owned_by(progress: crate::resumable::Progress<crate::resumable::DispatchOutcomes>, owner: &Arc<RuntimeKernel>) -> crate::resumable::Progress<crate::resumable::DispatchOutcomes> {
        match progress {
            crate::resumable::Progress::Await { mut continuation, requests } => {
                continuation.owner = Some(Arc::clone(owner));
                crate::resumable::Progress::Await { continuation, requests }
            }
            done => done,
        }
    }

    /// The kernel that owns `site`'s row: a scheduler for a program-wide row once a pool serves the program, else this one.
    pub fn owner_of_site(self: &Arc<Self>, trait_name: &str, row: &str) -> Arc<RuntimeKernel> {
        if row == crate::process_result::RUNTIME_SINGLETON || !self.scheduled_rows(trait_name) {
            return Arc::clone(self);
        }
        match self.owner_pool() {
            Some(pool) => Arc::clone(&pool.schedulers[pool.scheduler_of(trait_name, row)]),
            None => Arc::clone(self),
        }
    }

    /// Hand the rows of a tick this kernel does not own to their schedulers; answers the rows it keeps.
    pub(super) fn send_tick_rows(&self, trait_name: &str, tick: &str, rows: Vec<(String, String)>) -> Vec<(String, String)> {
        if !self.scheduled_rows(trait_name) {
            return rows;
        }
        let Some(pool) = self.owner_pool() else { return rows };
        let mut kept = Vec::new();
        let mut sent: BTreeMap<usize, Vec<(String, String)>> = BTreeMap::new();
        for (state_entity, row) in rows {
            let owner = pool.scheduler_of(trait_name, &row);
            if Some(owner) == self.owner_index {
                kept.push((state_entity, row));
            } else {
                sent.entry(owner).or_default().push((state_entity, row));
            }
        }
        for (owner, rows) in sent {
            pool.send(Some(owner), OwnerMessage::Tick { trait_name: trait_name.to_string(), tick: tick.to_string(), rows });
        }
        kept
    }
}

#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod store_ask_frame_tests {
    use super::*;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::json_value::from_json_value;
    use serde_json::json;

    fn served() -> Arc<RuntimeKernel> {
        let schema = from_json_value(&json!({ "name": "frames", "typeContractVersion": 1, "orbitals": [{
            "name": "Rows",
            "entity": { "name": "Ask", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Driver", "linkedEntity": "Ask",
                "stateMachine": { "states": [{ "name": "ready", "isInitial": true }], "transitions": [] } }],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Driver" }] }] }] }))
        .unwrap();
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), Default::default()));
        kernel.register_schema(schema).unwrap();
        let handles = Arc::new(crate::os_host::OsHandles::default());
        let native = Arc::new(crate::native_host::NativeHost::new(
            store,
            Arc::new(crate::credentials::Credentials::from_env(Default::default())),
            crate::os_host::OsGrants::default(),
            handles.clone(),
            Arc::new(|_: Option<&crate::resumable::CallSite>, _: Value| {}),
        ));
        let sink = Arc::new(crate::os_host::completion::KernelCompletionSink::new(
            kernel.clone(),
            Arc::new(move |request: &crate::resumable::IoRequest| native.answer(request)),
            Arc::new(|_: &crate::resumable::CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>| {}),
        ));
        handles.completions.set_sink(sink.clone());
        std::mem::forget(sink);
        std::mem::forget(handles);
        kernel
    }

    #[test]
    fn a_detached_delivery_to_a_store_asks_own_frame_steps_on_the_kernel_running_the_ask() {
        let kernel = served();
        let owner = kernel.viewer_owner("viewer").expect("a served program has schedulers");
        owner.store_ask_frames.write().insert("store-9".to_string());
        let _detached = DetachedScope::enter();
        assert!(matches!(owner.unit_owner("Driver", Some("store-9")).unwrap(), UnitOwner::Here(_)));
    }

    #[test]
    fn control_a_detached_delivery_to_the_drivers_program_frame_is_sent_to_its_owner() {
        let kernel = served();
        let owner = kernel.viewer_owner("viewer").expect("a served program has schedulers");
        owner.store_ask_frames.write().insert("store-9".to_string());
        let _detached = DetachedScope::enter();
        assert!(matches!(owner.unit_owner("Driver", Some(crate::process_result::RUNTIME_SINGLETON)).unwrap(), UnitOwner::Send(..)));
    }
}
