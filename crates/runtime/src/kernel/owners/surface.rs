//! The pool's setup, its host runner and its reports.

use super::*;

/// A store driver's turn under way, forgotten once it has sent all it decided. Dropped by an unwind, the process's calls
/// go with it, and each answers its askers as it drops: an ask never waits forever.
struct DriverTurn<'a> {
    pool: &'a OwnerPool,
    id: &'a ProcessId,
}

impl Drop for DriverTurn<'_> {
    fn drop(&mut self) {
        // Off the process's lock: ending a call mails its frame and wakes its askers.
        let lost = self.pool.procs.with(self.id, |proc| proc.driver.take()).flatten();
        drop(lost);
    }
}

/// What the host holds for the dispatch a scope of its serves, opaque to the kernel: a run started on a turn that carries
/// it carries it, and a unit that run calls another owner for is answered in it.
pub type HostHandle = Arc<dyn CallerScope>;

/// What a [`HostHandle`] is to the kernel: a runner recovers its own handle's type, and no other code tests it.
pub trait CallerScope: std::any::Any + Send + Sync {
    /// The scope a unit its dispatch calls on another owner is answered in; `None` when the runner that owns it makes one.
    fn ask_scope(&self) -> Option<Box<dyn super::process_drive::AskScope>> {
        None
    }

    /// The tab the dispatch this run belongs to serves.
    fn client(&self) -> Option<Arc<str>> {
        None
    }
}

/// What a host does for the messages its pool's mailboxes run: it gives the scope each dispatch's asks are answered in,
/// hears what a cascade nobody waits on did, and keeps the book of the keyed asks it deferred. The kernel drives every
/// cascade itself (P-058 step 11, W3).
pub trait OwnerRunner: Send + Sync {
    /// The driven lane this runner's pool runs its mailboxes on (EXEC-CONC-2); `None` when scheduler threads run them.
    fn lane(&self) -> Option<&super::scheduler::driven::DrivenLane> {
        None
    }
    /// Whether the kernel answers its steps' asks at the ask point itself: a kernel no host drives.
    fn kernel_answers(&self) -> bool {
        false
    }
    /// Whether the host's own thread answers the asks of a unit a caller waits on
    /// ([`RuntimeKernel::answer_calls_by_host`]).
    fn host_answers_asks(&self) -> bool {
        false
    }
    /// The scope the asks of the dispatch `of` names are answered in, for as long as that dispatch lives.
    fn scope(&self, of: super::process_drive::AskScopeOf<'_>) -> Box<dyn super::process_drive::AskScope>;
    /// A delivery's, a tick's or a host answer's route ended with `result`: `event` and `payload` are the route's,
    /// `client_id` the tab that asked.
    fn report(&self, site: &crate::resumable::CallSite, event: &str, payload: &Value, client_id: Option<&str>, result: Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>);
    /// Run a host's answer taken from a mailbox. `postponed` says the mailbox held it until [`Self::completion_waits`]
    /// answered false; a store call's completion is run with `false`.
    fn run_completion(&self, kernel: &RuntimeKernel, message: &super::Turn<'_>, completion: OwnerCompletion, postponed: bool);
    /// Whether the dispatch that asked `key` is still open: its completion is postponed in the owner's mailbox until it
    /// ends (EXEC-CONC-1).
    fn completion_waits(&self, key: &str, session_waits: &dyn Fn(&str) -> bool) -> bool;
    /// Hold the due `tick` of `trait_name` for the `.lolo` driver that runs this host's ticks; `false` with none.
    fn hold_due_tick_for_driver(&self, _trait_name: &str, _tick: &str) -> bool {
        false
    }
    /// Take the live items the kernel built, in order; the host relays each through `RuntimeKernel::live_release`.
    fn publish_live(&self, _items: Vec<crate::effects::LiveBroadcastItem>) {}
}

static NEXT_POOL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// What one kernel's mailbox turns have cost: messages run, and nanoseconds they ran (zero where the host has no monotonic
/// clock).
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct TurnStats {
    pub(crate) entries: u64,
    pub(crate) held_ns: u64,
}

/// How many schedulers run sessions, and as many again rows: one per core the program kernel does not already hold, at
/// least one.
fn scheduler_count() -> usize {
    std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(2, 9) - 1
}

impl OwnerPool {
    /// The program's one pool, made with its kernel (P-058 W19b): every process's mailbox and the scheduler places. A host
    /// serves it ([`RuntimeKernel::serve_owners`]); until then nothing runs its mailboxes.
    pub(crate) fn new(program: std::sync::Weak<RuntimeKernel>, trace: Arc<crate::dispatch_trace::TraceSwitch>) -> Arc<Self> {
        let sessions = scheduler_count();
        let count = 2 * sessions;
        let place_ids = (0..count).map(|_| super::NEXT_KERNEL_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)).collect();
        let runner: std::sync::Weak<dyn OwnerRunner> = std::sync::Weak::<super::here_runner::HereRunner>::new();
        let id = NEXT_POOL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Arc::new(OwnerPool { place_ids, sessions, procs: Default::default(), threads: std::sync::atomic::AtomicBool::new(false), follows: std::sync::atomic::AtomicBool::new(false), program, runner: orbital_core_base::sync::RwLock::new(runner), guest_name: Default::default(), record: Default::default(), calls: Default::default(), calls_open: Default::default(), id, due_ticks: Default::default(), host: Default::default(), sends_refused: Default::default(), viewer_dispatches: Default::default(), waits_made: Default::default(), turns: Default::default(), parks: Default::default(), park_log: Default::default(), held_for_opener: Default::default(), spare_turns: Default::default(), program_work: Origin::root().also(Work::Program), trace })
    }

    /// This pool's identity among the pools of the process.
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// The program kernel this pool serves.
    pub(crate) fn program(&self) -> std::sync::Weak<RuntimeKernel> {
        self.program.clone()
    }

    /// The one kernel every process of the program steps on (P-058 W16).
    pub(super) fn kernel(&self) -> Option<Arc<RuntimeKernel>> {
        self.program.upgrade()
    }

    /// A reply for work a host waits on that the kernel answers itself, ended with the viewers' dispatches when the program ends.
    /// On the calling-thread scheduler a send only enqueues, so its reply's waiter runs what is runnable until it lands.
    pub(crate) fn viewer_dispatches_reply_to(self: &Arc<Self>) -> (super::viewer_dispatch::ViewerReplyTo, super::viewer_dispatch::ViewerReply) {
        let (reply, mut waiting) = self.viewer_dispatches.reply_to(&self.program);
        if !self.threads() {
            waiting.here = Some(Arc::downgrade(self));
        }
        (reply, waiting)
    }

    pub(in crate::kernel) fn runner(&self) -> Option<Arc<dyn OwnerRunner>> {
        self.runner.read().upgrade()
    }

    pub(crate) fn threads(&self) -> bool {
        self.threads.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn host_answers_asks(&self) -> bool {
        self.runner().is_some_and(|runner| runner.host_answers_asks())
    }

    /// Whether this pool's program follows a controlled schedule.
    pub(crate) fn follows(&self) -> bool {
        self.follows.load(std::sync::atomic::Ordering::Acquire)
    }

    /// This pool's program follows a controlled schedule from now on.
    pub(crate) fn note_followed(&self) {
        self.follows.store(true, std::sync::atomic::Ordering::Release);
    }

    fn serve(&self, runner: std::sync::Weak<dyn OwnerRunner>) {
        self.threads.store(runner.upgrade().is_none_or(|runner| runner.lane().is_none()), std::sync::atomic::Ordering::Release);
        *self.runner.write() = runner;
    }

    /// The pool's calling-thread run queue, while its runner lives and runs mailboxes there.
    pub(crate) fn with_here_queue<R>(&self, f: impl FnOnce(&super::scheduler::driven::DrivenLane) -> R) -> Option<R> {
        let runner = self.runner()?;
        runner.lane().map(f)
    }

    /// Whether a turn of `session` waits on a call or a host ask, or its rest waits to run: the session is not quiet
    /// (EXEC-DIST-9).
    fn session_waits(&self, session: &str) -> bool {
        let waits = |proc: &mut Proc| proc.occupied() || proc.waits_parked() || proc.messages().any(|message| matches!(message, OwnerMessage::Continue(..)));
        self.procs.with(&ProcessId::viewer(session), waits).unwrap_or(false)
    }

    /// Whether a parked turn holds the program's mailbox (P-058 L1).
    fn program_held(&self) -> bool {
        self.procs.with(&ProcessId::Program, |proc| proc.held > 0).unwrap_or(false)
    }

    /// Whether any owner has messages waiting or one running, or a scheduler is running a dispatch it was handed
    /// directly (a completion of its row's ask): the program has work no open call shows.
    ///
    /// The mailboxes are read one after another: mail that reached an empty one meanwhile is work the walk may have passed.
    fn busy(&self) -> bool {
        let mailed = self.procs.times_mailed();
        let mut any = false;
        self.procs.each(|_, proc| any |= proc.busy());
        any || self.viewer_dispatches.open() > 0 || self.procs.times_mailed() != mailed
    }
}

impl RuntimeKernel {
    /// Hand program-wide rows to scheduler kernels from now on, their dispatches run by `runner` (EXEC-CONC-10). The
    /// schedulers are made the first time a row needs one.
    pub fn serve_owners(self: &Arc<Self>, runner: std::sync::Weak<dyn OwnerRunner>) {
        self.io.set_rows_in_kernel(runner.upgrade().is_some_and(|runner| runner.kernel_answers()));
        self.owners.serve(runner.clone());
        // A replaced handle is dropped once its guard is released (EXEC-CONC-15).
        let replaced = self.owner_runner.write().replace(runner);
        drop(replaced);
        *self.self_ref.write() = Some(Arc::downgrade(self));
    }

    /// The lane this kernel was made to be driven on (EXEC-CONC-2), which whatever serves it drains; `None` when it was
    /// made for scheduler threads.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub(crate) fn here_lane(self: &Arc<Self>) -> Option<Arc<super::scheduler::driven::DrivenLane>> {
        if self.config().scheduler == crate::config::HostScheduler::CallingThread {
            self.serve_here();
        }
        self.here_runner.get().and_then(|runner| runner.shared_queue())
    }

    /// Give a kernel no host drives its Program mailbox, run on the calling-thread scheduler (EXEC-CONC-2): from now on a
    /// host's dispatch is a message to its process, bounded at [`UNITS_PER_TURN`] units a turn, and the caller drains until
    /// the reply lands. A kernel a host already serves keeps that host.
    pub fn serve_here(self: &Arc<Self>) {
        if self.owner_runner.read().is_some() {
            return;
        }
        self.serve_with(super::here_runner::HereRunner::on(Some(Default::default())));
    }

    /// Serve this kernel's mailboxes on the process's scheduler threads, for a host that never drains them: it is woken
    /// ([`Self::on_landed`]) and takes. Chosen at the kernel's birth ([`crate::config::HostScheduler::Threads`]). The
    /// threads start with the first mail, are shared by every kernel of the process and are never stopped.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub(crate) fn serve_on_schedulers(self: &Arc<Self>) {
        if self.owner_runner.read().is_some() {
            return;
        }
        self.serve_with(super::here_runner::HereRunner::on(None));
    }

    /// Serve this guest's mailboxes on `opener`'s scheduler, named `name` there (EXEC-CONC-7): its own queue
    /// gives way to the opener's calling-thread queue, or to the scheduler threads that run the opener.
    pub(crate) fn serve_as_guest_of(self: &Arc<Self>, opener: &RuntimeKernel, name: &str) -> Result<(), KernelError> {
        let queue = match opener.owners.threads() {
            true => None,
            false => {
                let shared = opener.here_runner.get().and_then(|runner| runner.shared_queue());
                let served = shared.filter(|queue| opener.owners.with_here_queue(|served| std::ptr::eq(served, &**queue)) == Some(true));
                let Some(served) = served else {
                    let opened_by = opener.owners.guest_name.read().as_ref().map_or_else(|| format!("the program kernel of pool {}", opener.owners.id()), |guest| format!("the guest {guest}"));
                    return Err(KernelError::Internal(format!("guest {name}: its opener, {opened_by}, runs its mailboxes on the calling thread on a queue no guest can share")));
                };
                Some(served)
            }
        };
        *self.owners.guest_name.write() = Some(Arc::from(name));
        self.serve_with(super::here_runner::HereRunner::on(queue));
        // On scheduler threads each pool wakes its host itself: a guest's turns wake its opener's.
        if opener.owners.threads() {
            let (guest, opened_by) = (Arc::downgrade(&self.owners), Arc::downgrade(&opener.owners));
            self.on_landed(Arc::new(move || {
                let (Some(guest), Some(opened_by)) = (guest.upgrade(), opened_by.upgrade()) else { return };
                // The opener's latch decides what its host hears; the guest's never holds a wake back.
                guest.host.taken();
                if let Some(program) = opened_by.program.upgrade() {
                    program.ring_host();
                }
                opened_by.host.tell_until_taken();
            }));
        }
        Ok(())
    }

    fn serve_with(self: &Arc<Self>, runner: super::here_runner::HereRunner) {
        let runner = Arc::new(runner);
        let replaced = self.here_runner.take();
        self.here_runner.set(Some(Arc::clone(&runner)));
        // A guest shares its opener's queue, not its bell.
        #[cfg(feature = "std")]
        if let Some(queue) = runner.shared_queue() {
            queue.ring_also(self.host_wake());
        }
        let runner: Arc<dyn OwnerRunner> = runner;
        self.serve_owners(Arc::downgrade(&runner));
        drop(replaced);
    }

    /// What each owner's mailbox turns have cost (EXEC-CONC-10): the program kernel's and each scheduler's, for the host's
    /// report.
    pub(crate) fn turn_stats(&self) -> Vec<(String, TurnStats)> {
        let pool = &self.owners;
        let stats = pool.turns.lock();
        let at = |slot: usize| stats.get(slot).copied().unwrap_or_default();
        let mut out = vec![("program".to_string(), at(0))];
        out.extend((0..pool.place_ids.len()).map(|index| (format!("scheduler-{index}"), at(index + 1))));
        out
    }

    /// Messages waiting across the owner pool's mailboxes, each mailbox locked in turn.
    pub(crate) fn waiting_messages(&self) -> usize {
        let pool = &self.owners;
        let mut total = 0;
        pool.procs.each(|_, proc| total += proc.queue.len() + proc.opener_mail.len());
        total
    }

    /// The steps each place ran, by trait and event: (owner, trait, event, count, wall nanoseconds).
    pub(crate) fn step_costs(&self) -> Vec<(String, String, String, u64, u64)> {
        let mut out: Vec<(String, String, String, u64, u64)> = self
            .step_costs
            .iter()
            .flat_map(|shard| {
                let shard = shard.lock();
                shard
                    .iter()
                    .flat_map(|(place, by_trait)| by_trait.iter().flat_map(move |(trait_name, by_event)| by_event.iter().map(move |(event, (count, ns))| (owner_label(*place), trait_name.clone(), event.clone(), *count, *ns))))
                    .collect::<Vec<_>>()
            })
            .collect();
        out.sort_by_key(|row| std::cmp::Reverse(row.4));
        out
    }

    /// The open store calls, their asks booked and not answered, and the age in whole milliseconds of the oldest call: each
    /// driver answers for its own.
    pub(crate) fn store_call_counts(&self) -> (usize, usize, usize) {
        let (mut open, mut booked, mut oldest) = (0, 0, 0.0_f64);
        self.owners.procs.each(|_, proc| {
            open += proc.driver.as_ref().map_or(0, |driver| driver.open_count());
            booked += proc.driver.as_ref().map_or(0, |driver| driver.booked_count());
        });
        if open > 0 {
            let now = self.clock_now();
            let mut overdue = Vec::new();
            self.owners.procs.each(|id, proc| {
                if let Some(driver) = &proc.driver {
                    let (age, unlogged) = driver.oldest_age_ms(now);
                    oldest = oldest.max(age);
                    if unlogged {
                        overdue.push(id.clone());
                    }
                }
            });
            for id in overdue {
                self.owner_pool().tell_driver(id, crate::kernel::store_park::DriverMail::Overdue);
            }
        }
        (open, booked, oldest as usize)
    }

    /// The store calls with messages waiting or running in their own mailbox.
    pub(crate) fn store_call_mailbox_count(&self) -> usize {
        let pool = &self.owners;
        let mut total = 0;
        pool.procs.each(|id, proc| total += usize::from(id.is_store_call() && !proc.kept_by_call_only()));
        total
    }

    /// `session` was set up: its process lives until the session ends, and so does its mailbox (EXEC-CONC-1).
    /// `end_wanted`: whether every stream of it has already dropped.
    pub(in crate::kernel) fn session_mailbox_begins(&self, session: &str, end_wanted: bool) {
        self.owners.procs.keep(&ProcessId::viewer(session), end_wanted);
    }

    /// Every stream of `session` has dropped (`wanted`), or one is open again: its mailbox carries the fact for whoever
    /// lets its last hold go. The caller holds the session-lives lock and looks once it has released it.
    pub(in crate::kernel) fn session_wants_end(&self, session: &str, wanted: bool) {
        self.owners.procs.want_end(session, wanted);
    }

    /// `session` ended: its mailbox goes once it holds and runs nothing.
    pub(in crate::kernel) fn session_mailbox_ends(&self, session: &str) {
        self.owners.procs.release(&ProcessId::viewer(session));
    }

    /// Whether an owner kernel has a message waiting or running (EXEC-CONC-10): a host that ends a program once it is
    /// idle counts this as work in flight, as it counts an open call.
    pub fn owner_work_in_flight(&self) -> bool {
        let pool = &self.owners;
        pool.busy()
    }

    /// How many messages the program's mailbox holds waiting for their turn.
    pub fn queued_program_messages(&self) -> usize {
        self.owners.procs.with(&ProcessId::Program, |proc| proc.queue.len()).unwrap_or(0)
    }

    /// The ends of `session` its scheduler's mailbox holds, in mailbox order: `true` for one a host's thread waits on.
    pub fn queued_session_ends(&self, session: &str) -> Vec<bool> {
        let pool = &self.owners;
        pool.procs
            .with(&ProcessId::viewer(session), |proc| {
                proc.messages()
                    .filter_map(|message| match message {
                        OwnerMessage::EndSession { session: queued, ended, if_quiet: false, .. } if queued == session => Some(ended.is_some()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Answer every open owner call and viewer reply with `down`: the program ended.
    pub(in crate::kernel) fn end_owner_and_viewer_calls(&self, down: &super::call::Down) {
        let pool = &self.owners;
        pool.viewer_dispatches.end_open(down);
        pool.calls_open.end_all(down);
    }

    /// Viewers' dispatches sent and not answered, and those still waiting in a mailbox.
    pub(crate) fn viewer_dispatch_counts(&self) -> (usize, usize) {
        let pool = &self.owners;
        let mut queued = 0;
        pool.procs.each(|_, proc| queued += proc.messages().filter(|message| matches!(message, OwnerMessage::Dispatch(_))).count());
        (pool.viewer_dispatches.open(), queued)
    }

    /// Whether work is owed to `session` (EXEC-CONC-10): a message naming it waits or runs in some mailbox, an ask of its
    /// process is unanswered, or a turn working for it is parked. Read off the session's own record: such a session is
    /// not quiet.
    pub(crate) fn session_owes(&self, session: &str) -> bool {
        self.owners.procs.owes(session)
    }

    /// [`Self::session_owes`] asked from inside the session's own quiet check.
    pub(crate) fn session_owes_beside_check(&self, session: &str) -> bool {
        self.owners.procs.owes_beside_check(session)
    }

    /// Whether a dispatch of `session` waits on a call: that session's completions and ticks wait in its mailbox.
    pub(crate) fn session_waits_on_call(&self, session: &str) -> bool {
        self.owners.session_waits(session)
    }

    /// The sessions waiting on a call, and the dispatches waiting for such a session's turn.
    pub(crate) fn session_call_counts(&self) -> (usize, usize) {
        let mut held = 0;
        self.owners.procs.each(|id, proc| held += usize::from(id.of_session().is_some() && proc.held > 0));
        (held, 0)
    }

    /// The owner pool when its mailboxes run on scheduler threads, not on the calling thread.
    pub(in crate::kernel) fn owner_pool_on_threads(&self) -> Option<Arc<OwnerPool>> {
        Some(Arc::clone(self.owner_pool())).filter(|pool| pool.threads())
    }

    pub(crate) fn owner_pool(&self) -> &Arc<OwnerPool> {
        &self.owners
    }

    /// The program's mailbox, when a parked turn holds it now (P-058 L1).
    pub(crate) fn owner_hold_count(&self) -> usize {
        usize::from(self.owners.program_held())
    }

    /// The row processes parked turns hold now (P-058 L6).
    pub(crate) fn row_hold_count(&self) -> usize {
        let pool = &self.owners;
        let mut held = 0;
        pool.procs.each(|id, proc| held += usize::from(matches!(id, ProcessId::Row(..)) && proc.held > 0));
        held
    }

    /// The scheduler `viewer`'s dispatches run on.
    pub(crate) fn viewer_owner(&self, viewer: &str) -> Option<ProcessId> {
        Some(ProcessId::viewer(viewer))
    }

    /// Start this program's owner pool now rather than at its first dispatch, when a host serves its owners; answers
    /// whether one serves them.
    pub fn start_owners(&self) -> bool {
        true
    }

    /// Every process of this kernel's pool with a mailbox: its id, the mail waiting, whether a turn of it is parked on a
    /// call and whether one waits on a host ask.
    pub(crate) fn mailboxes(&self) -> Vec<(ProcessId, usize, bool, bool, u64, u8)> {
        let mut out = Vec::new();
        self.owner_pool().procs.each(|id, proc| {
            let mail = !proc.queue.is_empty() || !proc.opener_mail.is_empty();
            let arrival = if mail { proc.seq } else { 0 };
            let rank = if mail { proc.rank.load(std::sync::atomic::Ordering::Acquire) } else { RANK_LAST };
            out.push((id.clone(), proc.queue.len() + proc.opener_mail.len(), proc.held > 0, proc.asking > 0, arrival, rank));
        });
        out
    }

    /// Posted mail in this kernel's pool waits for its opener to take it.
    pub fn hold_mail_for_opener(&self) {
        self.owner_pool().held_for_opener.store(true, std::sync::atomic::Ordering::Release);
    }

    /// Whether posted mail in this kernel's pool waits for its opener to take it.
    pub fn holds_mail_for_opener(&self) -> bool {
        self.owner_pool().held_for_opener.load(std::sync::atomic::Ordering::Acquire)
    }

    /// The scheduler place `trait_name`'s row `row` steps at; `None` for the program's own.
    pub fn place_of_site(&self, trait_name: &str, row: &str) -> Option<usize> {
        let owner = self.owner_of_site(trait_name, row);
        self.owners.place_of(&owner)
    }

    /// The scheduler place a viewer's session steps at, once a host serves the program's owners.
    pub fn place_of_viewer(&self, viewer: &str) -> Option<usize> {
        let owner = self.viewer_owner(viewer)?;
        self.owners.place_of(&owner)
    }

    /// The scheduler place a store call steps at, once a host serves the program's owners.
    pub fn place_of_store_call(&self, frame: &str) -> Option<usize> {
        self.owner_pool().place_of(&ProcessId::store_call(frame))
    }
}

impl OwnerPool {
    /// Send `mail` to the store driver process `driver`. Only an ask is new work a full mailbox refuses: the end of one is
    /// never lost, or its place would be.
    pub(crate) fn tell_driver(self: &Arc<Self>, driver: ProcessId, mail: crate::kernel::store_park::DriverMail) {
        let how = if matches!(mail, crate::kernel::store_park::DriverMail::Ask(_)) { Deposit::Bounded } else { Deposit::PastBound };
        let _ = self.mail_as(driver, OwnerMessage::Driver(mail), how);
    }

    /// One turn of the store driver process `id`: it decides from its own calls, then sends what it decided.
    pub(super) fn run_driver_mail(self: &Arc<Self>, kernel: &RuntimeKernel, id: &ProcessId, mail: crate::kernel::store_park::DriverMail) {
        let ProcessId::Driver(name) = id else { return };
        let turn = DriverTurn { pool: self, id };
        // Held until what this turn decided is sent.
        let answer = match &mail {
            crate::kernel::store_park::DriverMail::Registered(answer) => Some(Arc::clone(answer)),
            _ => None,
        };
        let facts = crate::kernel::store_park::DriverFacts { max_open: kernel.io.max_open_of(name), now: kernel.clock_now(), wait: self.next_wait(), registered: kernel.program().driver_registration(name), declines: &|chain, origin| self.join_closes_cycle(chain, origin) };
        let mut sends = self.procs.with_or_new(id, |proc| proc.driver.get_or_insert_with(Default::default).take(mail, &facts));
        if let Some((asker, origin)) = sends.moved.take() {
            self.wait_moved(asker, &origin);
        }
        sends.answer();
        for pass in sends.passes {
            let frame = ProcessId::store_call(pass.key());
            self.mail(frame, OwnerMessage::Pass(pass));
        }
        drop(answer);
        core::mem::forget(turn);
    }

    /// The call of the store frame `frame` ended: its process hears it, whatever its mailbox holds.
    pub(crate) fn frame_call_ended(self: &Arc<Self>, frame: &ProcessId) {
        let _ = self.mail_as(frame.clone(), OwnerMessage::CallEnded, Deposit::PastBound);
    }

    /// What the frame of the open store ask `key` holds of its call.
    pub(crate) fn frame_call(&self, key: &str) -> Option<Arc<crate::kernel::store_park::FrameCall>> {
        self.procs.with(&ProcessId::store_call(key), |proc| proc.frame.clone()).flatten()
    }

    /// The store drivers that have a process now.
    pub(crate) fn driver_processes(&self) -> Vec<ProcessId> {
        self.procs.map.read().keys().filter(|id| matches!(id, ProcessId::Driver(_))).cloned().collect()
    }
}
