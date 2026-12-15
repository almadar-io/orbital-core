//! Supervision for the host's long-lived threads (G-ORBITAL-CORE-264), as Erlang supervises a process: a thread's body runs
//! under `catch_unwind`; a crash (a panic, or a failure the body reports) is logged with its cause and the body runs again
//! with the state it holds outside the closure intact; a body that crashes more than [`MAX_RESTARTS`] times within
//! [`RESTART_WINDOW`] is given up on, loudly, and stays in the table [`supervised_threads`] reports.

use std::any::Any;
use std::collections::{BTreeMap, VecDeque};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

/// Erlang's max restart intensity: a crash that recurs on every run (a deterministic fault) passes this within
/// milliseconds and is given up on, while a rare one (one bad request now and then) never comes near it.
pub const MAX_RESTARTS: usize = 10;
/// Erlang's restart period: long enough that a crash loop slowed by its own work (a 16 ms tick) is still caught.
pub const RESTART_WINDOW: Duration = Duration::from_secs(60);

/// How one run of a supervised body ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Exit {
    /// The thread's work is over on purpose (shutdown, the listener closed): the thread ends without a restart.
    Done,
    /// The body failed without panicking (the poller's `poll` erred): restarted as a crash is.
    Failed(String),
}

/// How a supervised thread ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Supervised {
    Ended,
    GaveUp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupervisedThread {
    pub name: String,
    pub restarts: u64,
    pub given_up: bool,
    pub last_crash: Option<String>,
}

fn table() -> &'static Mutex<BTreeMap<u64, SupervisedThread>> {
    static TABLE: OnceLock<Mutex<BTreeMap<u64, SupervisedThread>>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(BTreeMap::new()))
}

static RESTARTS: AtomicU64 = AtomicU64::new(0);

fn with_rows<R>(change: impl FnOnce(&mut BTreeMap<u64, SupervisedThread>) -> R) -> R {
    change(&mut table().lock().unwrap_or_else(PoisonError::into_inner))
}

fn panic_message(panic: &(dyn Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a panic with no message".to_string())
}

/// The give-up reaction of a thread whose only dependent is the host's health: the given-up row it leaves in the table
/// (`supervisedGivenUp`) is the whole report.
pub fn host_unhealthy() {}

/// Run `body` on this thread until it ends on purpose or is given up on. `on_give_up` runs once, after the row is
/// marked and before this returns, and tells whoever depends on the thread (EXEC-DIST-9, EXEC-CALL-1: what a process
/// leaves behind is heard as a named end); [`host_unhealthy`] names a thread nobody else waits on.
pub fn supervise(name: &str, mut body: impl FnMut() -> Exit, on_give_up: impl FnOnce()) -> Supervised {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    with_rows(|rows| rows.insert(id, SupervisedThread { name: name.to_string(), restarts: 0, given_up: false, last_crash: None }));
    let mut crashes: VecDeque<Instant> = VecDeque::new();
    loop {
        let why = match catch_unwind(AssertUnwindSafe(&mut body)) {
            Ok(Exit::Done) => {
                with_rows(|rows| rows.remove(&id));
                return Supervised::Ended;
            }
            Ok(Exit::Failed(why)) => why,
            Err(panic) => panic_message(panic.as_ref()),
        };
        let now = orbital_core_base::time_util::instant_now();
        crashes.push_back(now);
        while crashes.front().is_some_and(|at| now.duration_since(*at) > RESTART_WINDOW) {
            crashes.pop_front();
        }
        if crashes.len() > MAX_RESTARTS {
            let restarts = with_rows(|rows| {
                rows.get_mut(&id).map_or(0, |row| {
                    row.given_up = true;
                    row.last_crash = Some(why.clone());
                    row.restarts
                })
            });
            tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_OS, thread = name, crash = %why, restarts, max_restarts = MAX_RESTARTS, window_secs = RESTART_WINDOW.as_secs(), "a supervised thread crashed too often and is given up on: it no longer runs");
            on_give_up();
            return Supervised::GaveUp;
        }
        let restarts = with_rows(|rows| {
            rows.get_mut(&id).map_or(0, |row| {
                row.restarts += 1;
                row.last_crash = Some(why.clone());
                row.restarts
            })
        });
        RESTARTS.fetch_add(1, Ordering::Relaxed);
        tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_OS, thread = name, crash = %why, restarts, "a supervised thread crashed and is restarted");
    }
}

/// Spawn a thread named `name` that runs `body` under [`supervise`], `on_give_up` telling its dependents.
#[allow(clippy::disallowed_methods)] // every caller is itself allowed by name
pub fn spawn(name: String, body: impl FnMut() -> Exit + Send + 'static, on_give_up: impl FnOnce() + Send + 'static) -> std::io::Result<std::thread::JoinHandle<Supervised>> {
    std::thread::Builder::new().name(name.clone()).spawn(move || supervise(&name, body, on_give_up))
}

/// Every supervised thread still running or given up on (a thread that ended on purpose leaves the table).
pub fn supervised_threads() -> Vec<SupervisedThread> {
    table().lock().unwrap_or_else(PoisonError::into_inner).values().cloned().collect()
}

/// The supervision rows of the kernel's table report: threads held, restarts since the process began, threads given up on.
pub fn supervised_tables() -> Vec<(&'static str, usize)> {
    let threads = supervised_threads();
    let given_up = threads.iter().filter(|t| t.given_up).count();
    vec![
        ("supervisedThreads", threads.len()),
        ("supervisedRestarts", usize::try_from(RESTARTS.load(Ordering::Relaxed)).unwrap_or(usize::MAX)),
        ("supervisedGivenUp", given_up),
    ]
}

/// The row of the supervised thread named `name`, for a test that gave it a name no other thread has.
#[cfg(test)]
pub(crate) fn thread_named(name: &str) -> Option<SupervisedThread> {
    supervised_threads().into_iter().find(|t| t.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_body_that_panics_is_restarted_with_its_state_and_its_end_on_purpose_is_not_a_restart() {
        let mut runs = 0;
        let ended = supervise("supervise-test-restart", || {
            runs += 1;
            if runs < 3 {
                panic!("crash {runs}");
            }
            assert!(thread_named("supervise-test-restart").is_some_and(|t| t.restarts == 2 && t.last_crash.as_deref() == Some("crash 2")));
            Exit::Done
        }, host_unhealthy);
        assert_eq!((ended, runs), (Supervised::Ended, 3), "the state held outside the body survived both restarts");
        assert!(thread_named("supervise-test-restart").is_none(), "control: a thread that ended on purpose leaves the table");
    }

    #[test]
    fn a_reported_failure_restarts_the_body_as_a_panic_does() {
        let mut runs = 0;
        let ended = supervise("supervise-test-failed", || {
            runs += 1;
            if runs == 1 { Exit::Failed("poll failed".to_string()) } else { Exit::Done }
        }, host_unhealthy);
        assert_eq!((ended, runs), (Supervised::Ended, 2));
    }

    #[test]
    fn a_body_that_always_panics_is_given_up_on_after_the_limit_and_reported() {
        let mut runs = 0;
        let mut told = 0;
        let ended = supervise("supervise-test-give-up", || {
            runs += 1;
            panic!("always");
        }, || told += 1);
        assert_eq!(ended, Supervised::GaveUp);
        assert_eq!(told, 1, "the dependents were told once");
        assert_eq!(runs, MAX_RESTARTS + 1, "the limit's restarts, then the crash that passes it");
        let row = thread_named("supervise-test-give-up").expect("a given-up thread stays in the table");
        assert!(row.given_up && row.restarts == MAX_RESTARTS as u64 && row.last_crash.as_deref() == Some("always"), "{row:?}");
        let tables = supervised_tables();
        assert!(tables.iter().any(|(table, n)| *table == "supervisedGivenUp" && *n >= 1), "{tables:?}");
    }

    #[test]
    fn control_a_body_that_ends_at_once_runs_once() {
        let mut runs = 0;
        assert_eq!(supervise("supervise-test-once", || { runs += 1; Exit::Done }, || panic!("a thread that ended on purpose told its dependents it was given up on")), Supervised::Ended);
        assert_eq!(runs, 1);
    }
}
