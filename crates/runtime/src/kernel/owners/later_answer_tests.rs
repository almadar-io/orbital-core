    use super::*;
    use crate::kernel::here_runner::tests::{calling_kernel, held_turn};
    use crate::kernel::scheduler::driven::Drained;
    use crate::resumable::{GuestWorkOnce, IoRequest, PendingRequest, RequestId};

    type Done = crate::kernel::guest_hosting::GuestLegDone;

    fn waiting_work(n: u64, dones: &Arc<orbital_core_base::sync::Mutex<Vec<Done>>>) -> PendingRequest {
        let dones = Arc::clone(dones);
        let work = GuestWorkOnce::later(Box::new(move |done| dones.lock().push(done)));
        PendingRequest { id: RequestId::from_raw(n), request: IoRequest::GuestWork { op: "kernel/submit", work, key: None, site: None, reply: None } }
    }

    /// Park a turn whose join is still open: the join, the dones owed, and whether the ask is admitted now.
    fn parked_join() -> (Arc<RuntimeKernel>, LaterJoin, Arc<orbital_core_base::sync::Mutex<Vec<Done>>>, impl Fn() -> bool) {
        let kernel = calling_kernel();
        let parked = kernel.park_for_host(&kernel.program_turn(), held_turn(&kernel), None, true);
        let (pool, who, ask) = (Arc::clone(&parked.pool), parked.who.clone(), parked.asked.ask());
        let admitted = move || pool.procs.with(&who, |proc| proc.answering.contains(&ask)) == Some(true);
        (kernel, parked.join(), Arc::default(), admitted)
    }

    /// Park a turn and start `count` later asks: the dones still owed, and whether the ask is admitted now.
    fn started(count: u64) -> (Arc<orbital_core_base::sync::Mutex<Vec<Done>>>, impl Fn() -> bool) {
        let (kernel, mut join, dones, admitted) = parked_join();
        let later: Vec<_> = (1..=count).map(|n| waiting_work(n, &dones)).collect();
        assert!(join.start(&kernel, &later));
        join.close(|parked, _| drop(parked));
        (dones, move || {
            let _ = &kernel;
            admitted()
        })
    }

    /// What one step that asks two later works leaves pending, replayed over `journal`.
    fn pending_of_a_two_ask_step(kernel: &RuntimeKernel, journal: Vec<crate::resumable::Exchange>) -> Vec<IoRequest> {
        let dones = Arc::default();
        let works = [waiting_work(1, &dones), waiting_work(2, &dones)];
        let (_, end) = kernel.io.run_step_as(journal, Default::default(), Default::default(), |io| {
            for pending in &works {
                if let IoRequest::GuestWork { work, .. } = &pending.request {
                    let _withheld = io.guest_work("kernel/submit", work.clone(), Vec::new());
                }
            }
        });
        end.pending.iter().cloned().collect()
    }

    // EXEC-CONC-1: two asked dispatches of one step never share the asker's mailbox, so neither runs while the other is parked.
    #[test]
    fn one_step_hands_out_one_later_work_so_two_asked_dispatches_run_one_after_another() {
        assert_eq!(pending_of_a_two_ask_step(&calling_kernel(), Vec::new()).len(), 1);
    }

    #[test]
    fn control_the_second_later_work_is_handed_out_once_the_first_is_answered() {
        let kernel = calling_kernel();
        let first = pending_of_a_two_ask_step(&kernel, Vec::new()).remove(0);
        let answered = crate::resumable::Exchange::new(first, crate::resumable::IoAnswer::Substrate(Ok(orbital_core_base::value::Value::Null)));
        assert_eq!(pending_of_a_two_ask_step(&kernel, vec![answered]).len(), 1);
    }

    // EXEC-CONC-9a: work still out is waited for, never read as a self-wait, before the starter has closed the join.
    #[test]
    fn a_drain_waits_for_later_work_of_a_join_that_is_still_open() {
        let (kernel, mut join, dones, _admitted) = parked_join();
        assert!(join.start(&kernel, &[waiting_work(1, &dones)]));
        let done = dones.lock().pop().expect("started");
        let landed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (looked, first_look) = std::sync::mpsc::channel();
        let (ended, drained) = std::sync::mpsc::channel();
        let (pool, seen) = (Arc::clone(&join.parked.pool), Arc::clone(&landed));
        std::thread::spawn(move || {
            let end = pool.with_here_queue(|queue| {
                queue.drain_until(|| {
                    let _sent = looked.send(());
                    seen.load(std::sync::atomic::Ordering::SeqCst)
                })
            });
            let _sent = ended.send(end);
        });
        first_look.recv_timeout(std::time::Duration::from_secs(5)).expect("the drain looked");
        landed.store(true, std::sync::atomic::Ordering::SeqCst);
        done(Ok(orbital_core_base::value::Value::Null));
        assert_eq!(drained.recv_timeout(std::time::Duration::from_secs(5)), Ok(Some(Drained::Ready)));
        drop(join);
    }

    #[test]
    fn control_a_drain_is_idle_once_the_later_work_of_an_open_join_has_landed() {
        let (kernel, mut join, dones, _admitted) = parked_join();
        assert!(join.start(&kernel, &[waiting_work(1, &dones)]));
        let done = dones.lock().pop().expect("started");
        done(Ok(orbital_core_base::value::Value::Null));
        let (ended, drained) = std::sync::mpsc::channel();
        let pool = Arc::clone(&join.parked.pool);
        std::thread::spawn(move || {
            let _sent = ended.send(pool.with_here_queue(|queue| queue.drain_until(|| false)));
        });
        assert_eq!(drained.recv_timeout(std::time::Duration::from_secs(5)), Ok(Some(Drained::Idle)));
        drop(join);
    }

    /// Park a turn with one later ask out and the join closed: its hold, the answer owed, what hears the turn back, and
    /// how many asks hold the process.
    fn closed_with_hold() -> (LaterParked, Done, std::sync::mpsc::Receiver<usize>, impl Fn() -> usize) {
        let (kernel, mut join, dones, _admitted) = parked_join();
        assert!(join.start(&kernel, &[waiting_work(1, &dones)]));
        let done = dones.lock().pop().expect("started");
        let hold = join.parked_hold();
        let (pool, who) = (Arc::clone(&join.parked.pool), join.parked.who.clone());
        let (back, got) = std::sync::mpsc::channel();
        join.close(move |parked, replies| {
            drop(parked);
            let _sent = back.send(replies.len());
        });
        let asking = move || {
            let _ = &kernel;
            pool.procs.with(&who, |proc| proc.asking).unwrap_or(0)
        };
        (hold, done, got, asking)
    }

    #[test]
    fn a_dropped_hold_ends_the_turn_and_a_late_answer_resumes_nothing() {
        let (hold, done, got, asking) = closed_with_hold();
        assert_eq!(asking(), 1, "control: the parked turn holds its process");
        drop(hold);
        assert_eq!(asking(), 0, "the turn dropped with its hold");
        done(Ok(orbital_core_base::value::Value::Null));
        assert_eq!(got.recv_timeout(std::time::Duration::from_secs(5)), Err(std::sync::mpsc::RecvTimeoutError::Disconnected));
    }

    // EXEC-CONC-3: later work whose `done` is dropped uncalled on a worker mails the turn back and tells the host.
    #[test]
    fn a_later_work_dropped_uncalled_tells_the_host_and_ends_at_its_next_drain() {
        let (kernel, mut join, dones, _admitted) = parked_join();
        assert!(join.start(&kernel, &[waiting_work(1, &dones)]));
        let done = dones.lock().pop().expect("started");
        let (pool, who) = (Arc::clone(&join.parked.pool), join.parked.who.clone());
        join.close(|parked, _| drop(parked));
        let (woke, heard) = std::sync::mpsc::channel();
        let woke = std::sync::Mutex::new(woke);
        kernel.on_landed(Arc::new(move || {
            let _ = woke.lock().map(|woke| woke.send(()));
        }));
        std::thread::spawn(move || drop(done)).join().expect("the drop returns");
        assert_eq!(heard.recv_timeout(std::time::Duration::from_secs(5)), Ok(()), "the host was not told");
        kernel.settle_host_work();
        assert_eq!(pool.procs.with(&who, |proc| proc.asking).unwrap_or(0), 0, "the abandoned turn never ended");
    }

    #[test]
    fn control_a_held_turn_is_given_back_when_its_answer_lands() {
        let (hold, done, got, _asking) = closed_with_hold();
        done(Ok(orbital_core_base::value::Value::Null));
        assert_eq!(got.recv_timeout(std::time::Duration::from_secs(5)), Ok(1));
        drop(hold);
    }

    /// A turn run for `session`, parked in `row`'s process on a host ask that holds nothing.
    fn row_park_for(kernel: &Arc<RuntimeKernel>, session: &str, row: &ProcessId) -> HostParked {
        let context = Arc::new(crate::kernel::viewer_dispatch::RunContext::at_boundary(Some(Arc::from(session))));
        let turn = YieldedTurn { continuation: kernel.turn(context).idle_continuation(), held: None, what: "asked".into(), viewer: false, completion: false, session_turn: None, abandoned: false, resume: None, parked_ns: 0, asked: None, origin: Origin::root() };
        kernel.park_for_host(&kernel.mailbox_turn(kernel.owner_pool().plain_message(row.clone())), turn, None, false)
    }

    /// `ana` ends, waited for or not, while rows hold a park run for `ana` and one run for `bob`: each `(ended, abandoned)`.
    fn row_parks_after_ana_ends(waited: bool) -> [Option<(bool, bool)>; 2] {
        let kernel = calling_kernel();
        let rows = [ProcessId::row("Line", "k1"), ProcessId::row("Line", "k2")];
        let parks = [row_park_for(&kernel, "ana", &rows[0]), row_park_for(&kernel, "bob", &rows[1])];
        let (ran, end) = std::sync::mpsc::channel();
        if waited {
            kernel.end_session_then("ana", Box::new(move |done| ran.send(done).expect("the test listens")));
            kernel.settle_host_work();
            assert_eq!(end.try_recv(), Ok(true), "the waited end ran");
        } else {
            kernel.free_session("ana");
        }
        let seen = rows.map(|row| kernel.owner_pool().procs.with(&row, |proc| proc.host_parks.first().map(|park| (park.ended, park.turn.as_ref().is_some_and(|turn| turn.abandoned)))).flatten());
        drop(parks);
        kernel.settle_host_work();
        seen
    }

    // EXEC-CONC-9a: an end nobody waits for covers every process that holds a park for it.
    #[test]
    fn an_unwaited_session_end_abandons_a_park_a_row_process_holds_for_it() {
        assert_eq!(row_parks_after_ana_ends(false)[0], Some((true, true)));
    }

    #[test]
    fn a_waited_session_end_lets_a_row_s_park_finish() {
        assert_eq!(row_parks_after_ana_ends(true)[0], Some((false, false)));
    }

    #[test]
    fn control_a_session_end_leaves_a_row_s_park_of_another_session() {
        assert_eq!(row_parks_after_ana_ends(false)[1], Some((false, false)));
    }

    /// The asks holding the program's process and its records, after `end` ends a holding park.
    fn left_by_a_holding_park(end: fn(HostParked)) -> Option<(usize, usize)> {
        let kernel = calling_kernel();
        end(kernel.park_for_host(&kernel.program_turn(), held_turn(&kernel), None, true));
        kernel.settle_host_work();
        kernel.owner_pool().procs.with(&ProcessId::Program, |proc| (proc.asking, proc.host_parks.len()))
    }

    #[test]
    fn control_an_answered_park_lets_its_process_go() {
        assert_eq!(left_by_a_holding_park(|parked| parked.answer(Vec::new())), Some((0, 0)));
    }

    #[test]
    fn control_a_dropped_park_lets_its_process_go() {
        assert_eq!(left_by_a_holding_park(drop), Some((0, 0)));
    }

    #[test]
    fn work_posted_for_a_parked_ask_stays_admitted_until_its_last_answer_lands() {
        let (dones, admitted) = started(2);
        assert!(admitted(), "the starter returned with both answers owed");
        let first = dones.lock().pop().expect("started");
        first(Ok(orbital_core_base::value::Value::Null));
        assert!(admitted(), "one answer is still owed");
    }

    #[test]
    fn control_the_ask_is_no_longer_admitted_once_every_answer_has_landed() {
        let (dones, admitted) = started(1);
        let only = dones.lock().pop().expect("started");
        only(Ok(orbital_core_base::value::Value::Null));
        assert!(!admitted());
    }

    #[test]
    fn the_ask_stays_admitted_between_two_later_runs_of_one_batch() {
        let (kernel, mut join, dones, admitted) = parked_join();
        assert!(join.start(&kernel, &[waiting_work(1, &dones)]));
        let first = dones.lock().pop().expect("started");
        first(Ok(orbital_core_base::value::Value::Null));
        assert!(admitted(), "the starter has not closed the batch");
        assert!(join.start(&kernel, &[waiting_work(2, &dones)]));
        join.close(|parked, _| drop(parked));
        assert!(admitted(), "the second run's answer is owed");
    }

    #[test]
    fn control_a_closed_batch_of_two_runs_gives_back_every_reply_and_ends_the_admission() {
        let (kernel, mut join, dones, admitted) = parked_join();
        assert!(join.start(&kernel, &[waiting_work(1, &dones)]));
        assert!(join.start(&kernel, &[waiting_work(2, &dones)]));
        let (back, got) = std::sync::mpsc::channel();
        join.close(move |parked, replies| {
            drop(parked);
            let _sent = back.send(replies.len());
        });
        let owed: Vec<Done> = dones.lock().drain(..).collect();
        owed.into_iter().for_each(|done| done(Ok(orbital_core_base::value::Value::Null)));
        assert_eq!(got.recv_timeout(std::time::Duration::from_secs(5)), Ok(2));
        assert!(!admitted());
    }

    // EXEC-CONC-1: a message sent under the ask before any later work was started waits in the asking process's mailbox;
    // the first later work marks the ask as being answered, which admits it, so that mark wakes the mailbox.
    #[test]
    fn only_the_later_work_that_marks_the_ask_as_answered_wakes_the_asking_mailbox_for_it() {
        let (kernel, mut join, dones, admitted) = parked_join();
        let (pool, who) = (Arc::clone(&join.parked.pool), join.parked.who.clone());
        let wakes = || pool.procs.with(&who, |proc| proc.wakes).expect("a parked process keeps its mailbox");
        let before = wakes();
        assert!(join.start(&kernel, &[waiting_work(1, &dones)]));
        assert!(admitted());
        let first = wakes() - before;
        assert!(join.start(&kernel, &[waiting_work(2, &dones)]));
        let second = wakes() - before - first;
        assert_eq!(first, second + 1);
        join.close(|parked, _| drop(parked));
        let owed: Vec<Done> = dones.lock().drain(..).collect();
        owed.into_iter().for_each(|done| done(Ok(orbital_core_base::value::Value::Null)));
    }
