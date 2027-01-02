//! The native answerer of [`IoRequest::Os`]: one place every native host reaches through `answer_ports`.
//! Wasm hosts answer `Os` themselves, as they do `Random`. The grant check and handle ownership live in the
//! family modules; this file routes an op to its family and owns the handle tables.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

pub mod args;
pub mod completion;
pub mod ffi;
pub mod fs;
pub mod gpu;
pub mod net;
pub mod process;
pub mod sys;
pub mod stream_pump;
pub mod supervise;
#[cfg(unix)]
mod net_poll;
mod read_gate;
pub(crate) mod workers;

pub use orbital_core_base::os_grants::*;

use orbital_core_base::secret::Secret;
use orbital_core_base::value::Value;
use orbital_core_base::os::{family_of, OsError, OsErrorKind, OsFamily, OsOp};
use crate::resumable::{CallSite, IoAnswer, IoRequest, LaterDone};
use orbital_core_base::sync::Mutex;
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

/// Descriptors 0, 1 and 2 are the standard streams; allocated ids start here.
pub const FIRST_HANDLE_ID: i64 = 3;

/// One id sequence shared by every table that hands out handles, so `os/close` can tell an fd from a socket.
pub type IdCounter = Arc<AtomicI64>;

/// A `Mutex`-guarded id-to-entry table.
pub struct HandleSlab<T> {
    ids: IdCounter,
    entries: Mutex<HashMap<i64, T>>,
}

impl<T> HandleSlab<T> {
    pub fn new(ids: IdCounter) -> Self {
        Self {
            ids,
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub fn insert(&self, entry: T) -> i64 {
        let id = self.ids.fetch_add(1, Ordering::SeqCst);
        self.entries.lock().insert(id, entry);
        id
    }

    /// Run `f` on the entry `id` names; `None` when no such handle is open.
    pub fn with<R>(&self, id: i64, f: impl FnOnce(&mut T) -> R) -> Option<R> {
        self.entries.lock().get_mut(&id).map(f)
    }

    pub fn remove(&self, id: i64) -> Option<T> {
        self.entries.lock().remove(&id)
    }

    pub fn contains(&self, id: i64) -> bool {
        self.entries.lock().contains_key(&id)
    }

    pub fn clear(&self) {
        self.entries.lock().clear();
    }

    pub fn drain(&self) -> Vec<T> {
        self.entries.lock().drain().map(|(_, entry)| entry).collect()
    }
}

/// The handles one program instance owns; closed by [`OsHandles::close_all`] at teardown.
pub struct OsHandles {
    pub fs: fs::FsTable,
    pub process: process::ProcTable,
    pub net: net::NetTable,
    pub ffi: ffi::FfiTable,
    /// The `gpu/` answerer the embedding host installed; `None` answers every `gpu/` ask `unsupported`.
    pub gpu: crate::kernel::handle_slot::HandleSlot<dyn orbital_core_base::gpu::GpuAnswerer>,
    pub completions: Arc<completion::Completions>,
    /// Where `~/` and `./` paths and grants are anchored: the user's home and the directory the program started in.
    pub anchors: OsAnchors,
    /// The `kv/` stores of this program instance.
    pub kv: crate::kv_host::KvStores,
    /// Where the embedding host records what this program reads, when it does.
    pub reads: std::sync::OnceLock<orbital_core_base::read_set::ReadRecorder>,
}

impl Default for OsHandles {
    fn default() -> Self {
        let ids: IdCounter = Arc::new(AtomicI64::new(FIRST_HANDLE_ID));
        Self {
            fs: fs::FsTable::new(ids.clone()),
            process: process::ProcTable::default(),
            net: net::NetTable::new(ids),
            ffi: ffi::FfiTable::default(),
            gpu: Default::default(),
            completions: Arc::default(),
            anchors: OsAnchors::of_process(),
            kv: crate::kv_host::KvStores::default(),
            reads: std::sync::OnceLock::new(),
        }
    }
}

/// Whether the path an op is asked for rests on an environment variable.
fn rests_on_env(args: &[Value]) -> bool {
    args.first().and_then(AnchoredPath::from_value).is_some_and(|at| matches!(at.anchor, GrantAnchor::Env(_)))
}

impl OsHandles {
    /// Records what `request` reads: a file read or a folder listed in the state it has now, a path resolved by the links
    /// on it, any other ask of the host as one no later check covers. `followed` says whether the handler of a substrate
    /// op records its reads itself.
    pub(crate) fn note_ask(&self, request: &IoRequest, followed: impl Fn(&str) -> bool) {
        let Some(reads) = self.reads.get() else { return };
        match request {
            IoRequest::CancelCall { .. } => {}
            IoRequest::Substrate { op, .. } if followed(op) => {}
            IoRequest::Substrate { op, .. } => reads.note_unrepeatable(op),
            // The search notes each folder as it lists it.
            IoRequest::Os { op: OsOp::Glob, args, .. } if !rests_on_env(args) => {}
            IoRequest::Os { op, args, .. } => match self.path_read(*op, args) {
                Some(path) => {
                    if *op == OsOp::Realpath {
                        reads.note_links(&path);
                    }
                    // Resolving a folder does not read what is in it.
                    if *op != OsOp::Realpath || !path.is_dir() {
                        reads.note(&path);
                    }
                }
                None => reads.note_unrepeatable(op.name()),
            },
            _ => reads.note_unrepeatable("an ask of the host"),
        }
    }

    /// The file or folder `op` reads, as the operator itself names it; `None` for an operator that reads something else,
    /// or whose path rests on an environment variable.
    fn path_read(&self, op: OsOp, args: &[Value]) -> Option<std::path::PathBuf> {
        if !matches!(op, OsOp::ReadFile | OsOp::ListDir | OsOp::Realpath) || rests_on_env(args) {
            return None;
        }
        match resolve_anchored_args(op, args, &self.anchors).as_deref() {
            Ok([Value::String(path), ..]) => {
                let named = fs::ops::named_path(&self.anchors, self.fs.cwd.lock().as_deref(), path.as_str()).ok()?;
                fs::ops::lexical(&named)
            }
            _ => None,
        }
    }

    /// What this program instance reads for the environment variable `name`, `None` being unset.
    pub fn set_env(&self, name: &str, value: Option<String>) {
        self.process.env.lock().insert(name.to_string(), value);
    }

    /// The value this program instance reads for the environment variable `name`.
    pub fn env_value(&self, name: &str) -> Option<String> {
        if let Some(entry) = self.process.env.lock().get(name) {
            return entry.clone();
        }
        self.anchors.env.get(name).map(str::to_string)
    }

    /// Install the `gpu/` answerer; until one is installed every `gpu/` ask answers `unsupported`.
    pub fn install_gpu(&self, answerer: Arc<dyn orbital_core_base::gpu::GpuAnswerer>) {
        self.gpu.set(Some(answerer));
    }

    pub(crate) fn gpu_answerer(&self) -> Option<Arc<dyn orbital_core_base::gpu::GpuAnswerer>> {
        self.gpu.get()
    }

    /// Drop the pending completion of a deferred keyed call, as `cancel-call` of its key does: the operation is
    /// not stopped, its outcome is never delivered. `false` when the key has none pending.
    pub fn cancel_completion(&self, key: &str) -> bool {
        self.completions.cancel(key)
    }

    pub fn close_all(&self) {
        self.completions.clear();
        self.process.clear();
        self.fs.clear();
        self.net.clear();
        self.ffi.clear();
        if let Some(gpu) = self.gpu.get() {
            gpu.close_all();
        }
    }
}

/// Takes the outcome of unkeyed later work.
pub(super) type OsDone = Box<dyn FnOnce(Result<Value, OsError>) + Send>;

/// A keyed call's completion route.
pub(super) struct Keyed<'a> {
    key: &'a str,
    site: &'a CallSite,
}

/// Where later work's outcome goes: a keyed call's completion route ([`Keyed`]), whose caller may be refused, or the
/// parked turn that waits on it ([`OsDone`]), which only ever hears it.
pub(super) trait AnswerTarget: Sized {
    type Started;
    const KEYED: bool;

    /// The call was refused before it started.
    fn refused(self, error: OsError) -> Self::Started;

    /// Run a call's blocking `work` as the job `schedule` starts. `rest` is what the call holds until its answer has
    /// been handed on; `keep` takes it instead when a keyed call was cancelled.
    fn run<T: Send + 'static>(
        self,
        op: OsOp,
        completions: &Arc<completion::Completions>,
        schedule: impl FnOnce(workers::Job) -> std::io::Result<()>,
        work: impl FnOnce() -> (Result<Value, OsError>, T) + Send + 'static,
        keep: impl FnOnce(T) + Send + 'static,
    ) -> Self::Started;
}

/// An unkeyed call's answer, owed even when its job is dropped unrun.
struct OwedAnswer {
    op: OsOp,
    done: Option<OsDone>,
}

impl OwedAnswer {
    fn answer(mut self, outcome: Result<Value, OsError>) {
        if let Some(done) = self.done.take() {
            done(outcome);
        }
    }
}

impl Drop for OwedAnswer {
    fn drop(&mut self) {
        if let Some(done) = self.done.take() {
            done(Err(OsError::new(OsErrorKind::Crashed, format!("{}: the call ended without running", self.op.name()))));
        }
    }
}

impl AnswerTarget for Keyed<'_> {
    type Started = Result<(), OsError>;
    const KEYED: bool = true;

    fn refused(self, error: OsError) -> Result<(), OsError> {
        Err(error)
    }

    fn run<T: Send + 'static>(
        self,
        op: OsOp,
        completions: &Arc<completion::Completions>,
        schedule: impl FnOnce(workers::Job) -> std::io::Result<()>,
        work: impl FnOnce() -> (Result<Value, OsError>, T) + Send + 'static,
        keep: impl FnOnce(T) + Send + 'static,
    ) -> Result<(), OsError> {
        let Keyed { key, site } = self;
        completion::Completions::spawn_later_keeping(
            completions,
            key,
            site,
            |run| schedule(workers::job(run)),
            move |_| work(),
            |completions, key, site, (outcome, _rest): (Result<Value, OsError>, T)| completions.deliver(key, site, outcome),
            move |(_, rest)| keep(rest),
        )
        .map_err(|e| net::later_error(op, e, key))
    }
}

impl AnswerTarget for OsDone {
    type Started = ();
    const KEYED: bool = false;

    fn refused(self, error: OsError) {
        self(Err(error))
    }

    fn run<T: Send + 'static>(
        self,
        op: OsOp,
        _completions: &Arc<completion::Completions>,
        schedule: impl FnOnce(workers::Job) -> std::io::Result<()>,
        work: impl FnOnce() -> (Result<Value, OsError>, T) + Send + 'static,
        _keep: impl FnOnce(T) + Send + 'static,
    ) {
        // Held beside the job too, so a refused schedule answers its own error rather than the dropped job's.
        let owed = Arc::new(Mutex::new(Some(OwedAnswer { op, done: Some(self) })));
        let in_job = Arc::clone(&owed);
        let job: workers::Job = Box::new(move |refused| {
            let taken = in_job.lock().take();
            let Some(owed) = taken else { return };
            if let Some(error) = refused {
                return owed.answer(Err(net::io_error(op, &error)));
            }
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)) {
                Ok((outcome, rest)) => {
                    owed.answer(outcome);
                    drop(rest);
                }
                Err(_) => owed.answer(Err(OsError::new(OsErrorKind::Crashed, format!("{}: the host's work crashed", op.name())))),
            }
        });
        if let Err(error) = schedule(job) {
            let unanswered = owed.lock().take();
            if let Some(owed) = unanswered {
                owed.answer(Err(net::io_error(op, &error)));
            }
        }
    }
}

/// What a native host hands the answerer: the program's grants and its handles.
pub struct OsHost<'a> {
    pub grants: &'a OsGrants,
    pub handles: &'a OsHandles,
    /// Where an `os/send` credential segment's value is read, at the boundary; `None` holds no credential.
    pub secrets: Option<&'a dyn crate::secret_source::SecretSource>,
}


fn dispatch(
    op: OsOp,
    args: &[Value],
    key: Option<&str>,
    site: Option<&CallSite>,
    host: &OsHost<'_>,
) -> Result<Value, OsError> {
    let answered = match family_of(op) {
        OsFamily::Fs => fs::answer(op, args, key, site, host),
        OsFamily::Process => process::answer(op, args, key, site, host),
        OsFamily::Net => net::answer(op, args, key, site, host),
        OsFamily::Sys => sys::answer(op, args, key, site, host),
        OsFamily::Ffi => ffi::answer(op, args, key, site, host),
        OsFamily::Gpu => Some(gpu::answer(op, args, host)),
        OsFamily::Kv => Some(crate::kv_host::answer(op, args, host)),
        OsFamily::Dev => Some(Err(OsError::new(OsErrorKind::Unsupported, format!("{}: this host has no devices", op.name())))),
        OsFamily::Mem | OsFamily::Kernel | OsFamily::Proc | OsFamily::Sched | OsFamily::Clock => {
            Some(Err(OsError::new(OsErrorKind::Unsupported, format!("{}: answered by the kernel, never a host", op.name()))))
        }
    };
    // `os/close` takes an fd or a socket: the fs table is asked first, and a handle it does not own
    // (`None`) is offered to the net table.
    let answered = match (answered, op) {
        (None, OsOp::Close) => net::answer(op, args, key, site, host),
        (answered, _) => answered,
    };
    finish_answer(op, answered)
}

fn finish_answer(op: OsOp, answered: Option<Result<Value, OsError>>) -> Result<Value, OsError> {
    match (answered, op) {
        (Some(result), _) => result,
        (None, OsOp::Close) => Err(OsError::new(
            OsErrorKind::Closed,
            "os/close: not an open handle",
        )),
        (None, _) => Err(OsError::new(
            OsErrorKind::Unsupported,
            format!(
                "{}: this host does not implement the operation yet",
                op.name()
            ),
        )),
    }
}

/// A keyed call of a completion-deferring op under a declared route runs in the background when the host has a
/// completion sink; `None` means the call is answered in place. EXEC-QUEUE-10.
fn defer(
    op: OsOp,
    args: &[Value],
    key: Option<&str>,
    site: Option<&CallSite>,
    host: &OsHost<'_>,
) -> Option<Result<(), OsError>> {
    let (key, site) = (key?, site?);
    if !op.defers_completion() || host.handles.completions.sink().is_none() {
        return None;
    }
    Some(match op {
        OsOp::Wait => process::wait_later(args, key, site, host),
        OsOp::Read => fs::read_later(args, key, site, host),
        OsOp::Send => net::send_later(args, key, site, host),
        OsOp::Recv => net::recv_later(args, key, site, host),
        OsOp::Recvfrom => net::recvfrom_later(args, key, site, host),
        OsOp::StdinRead => process::stdin_later(args, key, site, host),
        OsOp::FfiCall => ffi::later(op, args, key, site, host),
        OsOp::GpuDeviceOpen | OsOp::GpuSubmit => gpu::later(op, args, key, site, host),
        _ if family_of(op) == OsFamily::Fs => fs::later(op, args, key, site, host),
        _ => return None,
    })
}

type SecretSource<'s> = &'s dyn Fn(&str, Option<&str>) -> Result<Option<String>, String>;

/// An `os/` ask's host and its arguments with paths anchored and credential segments filled, or the answer that
/// refuses it.
fn resolve_ask<'h, 'a>(host: Option<&'h OsHost<'a>>, request: &IoRequest) -> Result<(&'h OsHost<'a>, Vec<Value>), IoAnswer> {
    let IoRequest::Os { op, args, principal, .. } = request else {
        return Err(IoAnswer::Service(Err("not an os request".to_string())));
    };
    let Some(host) = host else {
        return Err(IoAnswer::Os(Err(OsError::no_os_host(*op))));
    };
    let resolved = match resolve_anchored_args(*op, args, &host.handles.anchors) {
        Ok(resolved) => resolved,
        Err(error) => return Err(IoAnswer::Os(Err(error))),
    };
    let held = |name: &str, owner: Option<&str>| host.secrets.ok_or_else(|| "no credential source is configured".to_string())?.secret_of(name, owner);
    let source: Option<SecretSource<'_>> = host.secrets.map(|_| &held as SecretSource<'_>);
    match orbital_core_base::os::resolve_credential_segments(*op, &resolved, principal.as_deref(), source) {
        Ok(resolved) => Ok((host, resolved)),
        Err(error) => Err(IoAnswer::Os(Err(error))),
    }
}

/// Answer an [`IoRequest::Os`]. With no host every op is `denied`: the `os/` family is closed by default.
pub fn answer_os(host: Option<&OsHost<'_>>, request: &IoRequest) -> IoAnswer {
    let (host, args) = match resolve_ask(host, request) {
        Ok(resolved) => resolved,
        Err(answer) => return answer,
    };
    let IoRequest::Os { op, key, site, .. } = request else {
        return IoAnswer::Service(Err("not an os request".to_string()));
    };
    let _span = tracing::trace_span!(target: orbital_core_base::logging::ns::RUNTIME_OS, "os ask", op = ?op, keyed = key.is_some()).entered();
    let args = &args;
    if let Some(started) = defer(*op, args, key.as_deref(), site.as_ref(), host) {
        return match started {
            Ok(()) => IoAnswer::ServiceDeferred,
            Err(error) => IoAnswer::Os(Err(error)),
        };
    }
    IoAnswer::Os(dispatch(*op, args, key.as_deref(), site.as_ref(), host).map(Secret::new))
}

/// [`answer_os`] for a call that is later work: it returns at once and `done` takes the answer when the call ends.
pub(crate) fn answer_os_later(host: Option<&OsHost<'_>>, request: &IoRequest, done: LaterDone) {
    let (host, args) = match resolve_ask(host, request) {
        Ok(resolved) => resolved,
        Err(answer) => return done(answer),
    };
    let IoRequest::Os { op, .. } = request else {
        return done(IoAnswer::Service(Err("not an os request".to_string())));
    };
    let target: OsDone = Box::new(move |outcome| done(IoAnswer::Os(outcome.map(Secret::new))));
    match *op {
        OsOp::Read => fs::read_to(&args, target, host),
        OsOp::Recv => net::recv_to(&args, target, host),
        OsOp::Recvfrom => net::recvfrom_to(&args, target, host),
        OsOp::StdinRead => process::stdin_to(&args, target, host),
        OsOp::Send => net::send_to(&args, target, host),
        OsOp::Wait => process::wait_to(&args, target, host),
        other => target.refused(OsError::new(OsErrorKind::Invalid, format!("{}: not an op that is later work", other.name()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_recorded_read_names_the_file_the_operator_opens() {
        let home = tempfile::tempdir().unwrap();
        let handles = OsHandles { anchors: OsAnchors { home: Some(home.path().to_path_buf()), ..OsAnchors::default() }, ..OsHandles::default() };
        let named = |raw: &str| handles.path_read(OsOp::ReadFile, &[Value::string(raw.to_string())]);
        assert_eq!(named("~/.orb/pack.json"), Some(home.path().join(".orb/pack.json")), "under the home folder, not a folder named ~");
        assert_eq!(named("/etc/hosts"), Some("/etc/hosts".into()), "control: an absolute path is itself");
        assert_eq!(named("/etc/ssh/../hosts"), Some("/etc/hosts".into()), "as the operator folds it, before any link is followed");
        assert_eq!(named("pack.json"), None, "no working directory: the operator refuses it and nothing is named");
        *handles.fs.cwd.lock() = Some(home.path().to_path_buf());
        assert_eq!(named("pack.json"), Some(home.path().join("pack.json")), "under the directory os/chdir set");
        assert_eq!(handles.path_read(OsOp::Getenv, &[Value::string("HOME".to_string())]), None, "control: not a file");
    }
    use orbital_core_base::json_value::from_json_value;

    fn ask(op: OsOp) -> IoRequest {
        IoRequest::Os {
            op,
            args: Vec::new(),
            key: None,
            site: None, principal: None, orbital: None
        }
    }

    fn with_host<R>(check: impl FnOnce(&OsHost<'_>) -> R) -> R {
        let grants = OsGrants::default();
        let handles = OsHandles::default();
        check(&OsHost {
            grants: &grants,
            handles: &handles,
            secrets: None,
        })
    }

    fn anchored_value(json: serde_json::Value) -> Value {
        from_json_value(&json).expect("value")
    }

    fn os_answer(op: OsOp, args: Vec<Value>, grants: &OsGrants, handles: &OsHandles) -> Result<Value, OsError> {
        let request = IoRequest::Os { op, args, key: None, site: None, principal: None, orbital: None };
        match answer_os(Some(&OsHost { grants, handles, secrets: None }), &request) {
            IoAnswer::Os(answer) => answer.map(Secret::into_inner),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_read_that_cannot_be_scheduled_answers_its_real_error() {
        let completions = Arc::new(completion::Completions::default());
        let asked = |refuse: bool| {
            let (tx, rx) = std::sync::mpsc::channel();
            let done: OsDone = Box::new(move |outcome| {
                let _ = tx.send(outcome);
            });
            done.run(
                OsOp::Recv,
                &completions,
                move |job| {
                    if refuse {
                        drop(job);
                        return Err(std::io::Error::other("no worker to start"));
                    }
                    job(None);
                    Ok(())
                },
                || (Ok(Value::Bool(true)), ()),
                |()| {},
            );
            rx.recv_timeout(std::time::Duration::from_secs(5)).expect("answered")
        };
        let error = asked(true).expect_err("refused");
        assert_eq!(error.kind, OsErrorKind::Io, "{}", error.message);
        assert!(error.message.contains("no worker to start"), "{}", error.message);
        assert!(matches!(asked(false), Ok(Value::Bool(true))), "control: a scheduled read answers its work");
    }

    #[test]
    fn a_read_refused_after_its_job_was_accepted_answers_the_real_error() {
        let completions = Arc::new(completion::Completions::default());
        let (tx, rx) = std::sync::mpsc::channel();
        let done: OsDone = Box::new(move |outcome| {
            let _ = tx.send(outcome);
        });
        let accepted = Arc::new(Mutex::new(None));
        let held = Arc::clone(&accepted);
        done.run(
            OsOp::Recv,
            &completions,
            move |job| {
                *held.lock() = Some(job);
                Ok(())
            },
            || (Ok(Value::Bool(true)), ()),
            |()| {},
        );
        assert!(rx.try_recv().is_err(), "control: an accepted read is not answered yet");
        let job: workers::Job = accepted.lock().take().expect("accepted");
        job(Some(std::io::Error::other("no worker to start")));
        let error = rx.recv_timeout(std::time::Duration::from_secs(5)).expect("answered").expect_err("refused");
        assert_eq!(error.kind, OsErrorKind::Io, "{}", error.message);
        assert!(error.message.contains("no worker to start"), "{}", error.message);
    }

    fn later(grants: &Arc<OsGrants>, handles: &Arc<OsHandles>, op: OsOp, args: Vec<Value>) -> std::sync::mpsc::Receiver<Result<Value, OsError>> {
        let (tx, rx) = std::sync::mpsc::channel();
        let (returned_tx, returned) = std::sync::mpsc::channel();
        let (grants, handles) = (Arc::clone(grants), Arc::clone(handles));
        std::thread::spawn(move || {
            let request = IoRequest::Os { op, args, key: None, site: None, principal: None, orbital: None };
            answer_os_later(Some(&OsHost { grants: &grants, handles: &handles, secrets: None }), &request, Box::new(move |answer| {
                let IoAnswer::Os(outcome) = answer else { return };
                let _ = tx.send(outcome.map(Secret::into_inner));
            }));
            let _ = returned_tx.send(());
        });
        returned.recv_timeout(std::time::Duration::from_secs(5)).expect("the ask held its caller");
        rx
    }

    #[cfg(unix)]
    #[test]
    fn an_unkeyed_wait_returns_at_once_and_answers_when_the_child_ends() {
        let grants = Arc::new(OsGrants { exec: vec!["/bin/sh".to_string()], ..OsGrants::default() });
        let handles = Arc::new(OsHandles::default());
        let options = from_json_value(&serde_json::json!({ "stdin": "pipe" })).expect("value");
        let args = vec![Value::string("/bin/sh"), Value::Array(vec![Value::string("-c"), Value::string("read x; exit 3")].into_iter().collect()), options];
        let spawned = os_answer(OsOp::Spawn, args, &grants, &handles).expect("spawned");
        let field = |name: &str| spawned.as_object().and_then(|m| m.get(name)).cloned().expect("field");
        let answered = later(&grants, &handles, OsOp::Wait, vec![field("pid")]);
        assert!(answered.try_recv().is_err(), "the child still reads its stdin");
        os_answer(OsOp::Close, vec![field("stdin")], &grants, &handles).expect("closed");
        let status = answered.recv_timeout(std::time::Duration::from_secs(5)).expect("answered").expect("waited");
        assert_eq!(status.as_object().and_then(|m| m.get("code")), Some(&Value::Number(3.0)));
        let unknown = later(&grants, &handles, OsOp::Wait, vec![field("pid")]);
        let error = unknown.recv_timeout(std::time::Duration::from_secs(5)).expect("answered").expect_err("reaped");
        assert_eq!(error.kind, OsErrorKind::Closed, "control: a reaped child is refused through done");
    }

    #[test]
    fn an_unkeyed_send_to_a_peer_that_never_reads_does_not_hold_its_caller() {
        use orbital_core_base::os_grants::{NetGrant, NetKind};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let grants = Arc::new(OsGrants { net: vec![NetGrant { target: format!("127.0.0.1:{port}"), kinds: vec![NetKind::Tcp] }], ..OsGrants::default() });
        let handles = Arc::new(OsHandles::default());
        let connected = os_answer(OsOp::TcpConnect, vec![Value::string("127.0.0.1"), Value::Number(f64::from(port))], &grants, &handles).expect("connected");
        let sock = connected.as_object().and_then(|m| m.get("sock")).cloned().expect("sock");
        let (peer, _) = listener.accept().expect("accept");
        let stuck = later(&grants, &handles, OsOp::Send, vec![sock.clone(), Value::bytes(vec![b'a'; 32 * 1024 * 1024])]);
        drop(peer);
        drop(listener);
        let outcome = stuck.recv_timeout(std::time::Duration::from_secs(30)).expect("answered through done");
        assert!(outcome.is_err(), "the peer took none of it: {outcome:?}");
        let closed = later(&grants, &handles, OsOp::Send, vec![Value::Number(9999.0), Value::bytes(b"x".to_vec())]);
        assert!(closed.recv_timeout(std::time::Duration::from_secs(5)).expect("answered").is_err(), "control: a refused send answers through done");
    }

    #[test]
    fn a_native_host_refuses_os_fetch_typed_and_names_the_ports_it_speaks_http_over() {
        let (grants, handles) = (OsGrants::default(), OsHandles::default());
        let error = os_answer(OsOp::Fetch, vec![Value::string("GET"), Value::string("https://a.example.test/")], &grants, &handles).expect_err("a native host performs no fetch");
        assert_eq!(error.kind, OsErrorKind::Unsupported);
        assert!(error.message.contains("os/tcp-connect") && error.message.contains("os/tls-upgrade"), "{}", error.message);
        let control = os_answer(OsOp::Exists, vec![Value::string("/")], &grants, &handles);
        assert_ne!(control.err().map(|e| e.kind), Some(OsErrorKind::Unsupported), "control: a supported op is not refused as unsupported");
    }

    #[test]
    fn a_native_host_refuses_a_streamed_os_fetch_typed_and_answers_no_handle_for_it() {
        let (grants, handles) = (OsGrants::default(), OsHandles::default());
        let request = Value::object(orbital_core_base::value::ValueMap::from_iter([("stream".into(), Value::Bool(true))]));
        let error = os_answer(OsOp::Fetch, vec![Value::string("GET"), Value::string("https://a.example.test/"), request], &grants, &handles).expect_err("a native host performs no fetch, streamed or not");
        assert_eq!(error.kind, OsErrorKind::Unsupported);
        let recv = os_answer(OsOp::Recv, vec![Value::Number(1.0), Value::Number(16.0)], &grants, &handles).expect_err("no socket 1 is open");
        assert_ne!(recv.kind, OsErrorKind::Unsupported, "control: os/recv on a native host is a socket read, refused as a closed handle, not as a fetch");
    }

    /// Operators whose success payload the table declares but this host cannot answer in a unit fixture, each
    /// with the reason; every other declared payload is run below.
    const NOT_RUN: &[(&str, &str)] = &[
        ("mem/submit", "kernel-owned: answered by the kernel, never a host (EXEC-METAL-1)"),
        ("audio/decode", "kernel-owned: answered by the kernel, never a host (EXEC-METAL-1)"),
        ("kernel/submit", "kernel-owned: answered by the kernel, never a host (EXEC-METAL-1)"),
        ("proc/submit", "kernel-owned: answered by the kernel, never a host (EXEC-METAL-1)"),
        ("sched/submit", "kernel-owned: answered by the kernel, never a host (EXEC-METAL-1)"),
        ("clock/submit", "kernel-owned: answered by the kernel, never a host (EXEC-METAL-1)"),
        ("ffi/call", "needs a foreign library; answered by the native host's ffi feature, exercised in its own tests"),
        ("gpu/device-open", "needs a GPU; answered by the installed answerer (orbital-canvas), its payloads exercised in canvas's own tests"),
        ("gpu/device-close", "needs a GPU; answered by the installed answerer (orbital-canvas), its payloads exercised in canvas's own tests"),
        ("gpu/buffer-create", "needs a GPU; answered by the installed answerer (orbital-canvas), its payloads exercised in canvas's own tests"),
        ("gpu/texture-create", "needs a GPU; answered by the installed answerer (orbital-canvas), its payloads exercised in canvas's own tests"),
        ("gpu/sampler-create", "needs a GPU; answered by the installed answerer (orbital-canvas), its payloads exercised in canvas's own tests"),
        ("gpu/query-create", "needs a GPU; answered by the installed answerer (orbital-canvas), its payloads exercised in canvas's own tests"),
        ("gpu/shader-create", "needs a GPU; answered by the installed answerer (orbital-canvas), its payloads exercised in canvas's own tests"),
        ("gpu/pipeline-create", "needs a GPU; answered by the installed answerer (orbital-canvas), its payloads exercised in canvas's own tests"),
        ("gpu/bind-group-create", "needs a GPU; answered by the installed answerer (orbital-canvas), its payloads exercised in canvas's own tests"),
        ("gpu/submit", "needs a GPU; answered by the installed answerer (orbital-canvas), its payloads exercised in canvas's own tests"),
        ("gpu/release", "needs a GPU; answered by the installed answerer (orbital-canvas), its payloads exercised in canvas's own tests"),
        ("os/watch-files", "a stream the host does not implement (G-ORB-307)"),
        ("os/watch-process", "a stream the host does not implement (G-ORB-307)"),
        ("os/watch-signal", "a stream the host does not implement (G-ORB-307)"),
        ("os/watch-env", "a stream the host does not implement (G-ORB-307)"),
        ("os/watch-port", "a stream the host does not implement (G-ORB-307)"),
        ("os/watch-cron", "a stream the host does not implement (G-ORB-307)"),
        ("os/stdin-read", "reads the test process's own stdin"),
        ("os/stdout-write", "writes the test process's own stdout"),
        ("os/stderr-write", "writes the test process's own stderr"),
        ("os/isatty", "depends on how the test process is attached"),
        ("os/tty-size", "needs a terminal"),
        ("os/tcp-listen", "a stream: its first answer arrives through the completion sink (net/tests.rs)"),
        ("os/tls-upgrade", "a kernel op: the kernel answers it and a host implements no TLS (kernel/tls_sockets.rs)"),
        ("os/fetch", "a browser host performs it; a native host refuses it typed (a_native_host_refuses_os_fetch_typed...)"),
        ("os/dns-resolve", "needs a resolver"),
        ("os/mmio-read", "no devices on this host"),
        ("os/mmio-write", "no devices on this host"),
        ("os/irq-wait", "no devices on this host"),
        ("os/irq-ack", "no devices on this host"),
    ];

    fn fits(declared: &str, value: &Value) -> bool {
        match declared {
            "string" => matches!(value, Value::String(_)),
            "bytes" => matches!(value, Value::Bytes(_)),
            "number" => matches!(value, Value::Number(_) | Value::Int(_)),
            "int" => value.as_int().is_some(),
            "boolean" => matches!(value, Value::Bool(_)),
            "array" => matches!(value, Value::Array(_)),
            "object" => matches!(value, Value::Object(_)),
            other => panic!("the conformance check does not know the declared type {other}"),
        }
    }

    /// Checks `answer` against the success shape the operator table declares for `op`: no undeclared field, every
    /// declared field that is not optional present, each of the declared type.
    fn assert_answers_the_table_shape(op: OsOp, answer: &Value) {
        use orbital_core_base::language::registry::{get_operator, OperatorTypeRef, OperatorTypeRefKind};
        let produces = get_operator(op.name()).and_then(|operator| operator.effect.as_ref()).and_then(|effect| effect.produces.as_ref());
        let Some(OperatorTypeRef::Tagged(OperatorTypeRefKind::Object { fields, optional, .. })) = produces else {
            panic!("{} declares no success payload", op.name());
        };
        let Value::Object(answered) = answer else { panic!("{} answered {answer:?}, not an object", op.name()) };
        for (name, value) in answered.iter() {
            let declared = fields.get(name.as_str()).unwrap_or_else(|| panic!("{} answered the undeclared field {name}", op.name()));
            assert!(fits(declared.kind_name(), value), "{}: {name} is declared {} but answered {value:?}", op.name(), declared.kind_name());
        }
        for (name, declared) in fields {
            if name == "key" || optional.contains(name) {
                continue;
            }
            let value = answered.get(name.as_str()).unwrap_or_else(|| panic!("{} did not answer the declared field {name}", op.name()));
            assert!(fits(declared.kind_name(), value), "{}: {name} is declared {} but answered {value:?}", op.name(), declared.kind_name());
        }
    }

    #[test]
    #[should_panic(expected = "undeclared field")]
    fn the_conformance_check_refuses_an_undeclared_field() {
        assert_answers_the_table_shape(OsOp::Pid, &anchored_value(serde_json::json!({ "pid": 1, "extra": 2 })));
    }

    #[test]
    #[should_panic(expected = "did not answer the declared field")]
    fn the_conformance_check_refuses_a_missing_declared_field() {
        assert_answers_the_table_shape(OsOp::Pid, &anchored_value(serde_json::json!({})));
    }

    #[test]
    #[should_panic(expected = "is declared number")]
    fn the_conformance_check_refuses_a_field_of_the_wrong_type() {
        assert_answers_the_table_shape(OsOp::Pid, &anchored_value(serde_json::json!({ "pid": "1" })));
    }

    #[test]
    fn the_conformance_check_admits_an_optional_field_absent_and_a_null_value_is_not_absence() {
        assert_answers_the_table_shape(OsOp::Getenv, &anchored_value(serde_json::json!({})));
        assert_answers_the_table_shape(OsOp::Getenv, &anchored_value(serde_json::json!({ "value": "x" })));
        let null = std::panic::catch_unwind(|| assert_answers_the_table_shape(OsOp::Getenv, &anchored_value(serde_json::json!({ "value": null }))));
        assert!(null.is_err(), "getenv answers no value, never a null one");
    }

    #[test]
    fn every_os_answer_has_the_success_shape_the_operator_table_declares() {
        use orbital_core_base::os_grants::{NetGrant, NetKind};
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("real");
        let text = |p: &std::path::Path| Value::string(p.to_string_lossy().into_owned());
        let s = |t: &str| Value::string(t.to_string());
        let n = |v: f64| Value::Number(v);
        let object = |json: serde_json::Value| -> Value { from_json_value(&json).expect("value") };
        let list = |items: Vec<Value>| Value::Array(items.into_iter().collect());
        let tcp = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let tcp_port = tcp.local_addr().unwrap().port();
        let free_udp = |_: u8| std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let (udp_a, udp_b) = (free_udp(0), free_udp(1));
        let grants = OsGrants {
            fs: vec![FsGrant { glob: format!("{}/**", root.display()), modes: vec![FsMode::Read, FsMode::Write, FsMode::Create, FsMode::Remove, FsMode::Meta] }],
            exec: vec!["/bin/sh".to_string()],
            net: vec![
                NetGrant { target: format!("127.0.0.1:{tcp_port}"), kinds: vec![NetKind::Tcp] },
                NetGrant { target: format!("127.0.0.1:{udp_a}"), kinds: vec![NetKind::Udp] },
                NetGrant { target: format!("127.0.0.1:{udp_b}"), kinds: vec![NetKind::Udp] },
            ],
            env: vec!["ORB_CONFORMANCE_X".to_string()],
            sys: vec![SysKind::Identity, SysKind::Cpu],
            kv: [("conformance".to_string(), vec![KvMode::Read, KvMode::Write])].into_iter().collect(),
            ..OsGrants::default()
        };
        let handles = OsHandles { kv: crate::kv_host::KvStores::memory("conformance", "en"), ..OsHandles::default() };
        let ran = std::cell::RefCell::new(std::collections::BTreeSet::new());
        let run = |op: OsOp, args: Vec<Value>| -> Value {
            let answer = os_answer(op, args, &grants, &handles).unwrap_or_else(|e| panic!("{} failed: {e:?}", op.name()));
            assert_answers_the_table_shape(op, &answer);
            ran.borrow_mut().insert(op.name());
            answer
        };
        let field = |v: &Value, name: &str| match v {
            Value::Object(m) => m.get(name).cloned().unwrap_or_else(|| panic!("no {name} in {v:?}")),
            other => panic!("{other:?}"),
        };
        let (a, copy, moved, hard, soft, sub) = (root.join("a.txt"), root.join("b.txt"), root.join("c.txt"), root.join("d.txt"), root.join("s.lnk"), root.join("sub"));

        run(OsOp::WriteFile, vec![text(&a), Value::bytes(b"hello".to_vec())]);
        run(OsOp::AppendFile, vec![text(&a), Value::bytes(b"!".to_vec())]);
        run(OsOp::ReadFile, vec![text(&a)]);
        let fd = field(&run(OsOp::Open, vec![text(&a), s("r+")]), "fd");
        run(OsOp::Read, vec![fd.clone(), n(2.0)]);
        run(OsOp::Seek, vec![fd.clone(), n(0.0), s("set")]);
        run(OsOp::Write, vec![fd.clone(), Value::bytes(b"x".to_vec())]);
        run(OsOp::Fsync, vec![fd.clone()]);
        run(OsOp::Close, vec![fd]);
        run(OsOp::Truncate, vec![text(&a), n(3.0)]);
        run(OsOp::Copy, vec![text(&a), text(&copy)]);
        run(OsOp::Rename, vec![text(&copy), text(&moved)]);
        run(OsOp::Link, vec![text(&a), text(&hard)]);
        run(OsOp::Symlink, vec![text(&a), text(&soft)]);
        run(OsOp::Readlink, vec![text(&soft)]);
        run(OsOp::Mkdir, vec![text(&sub)]);
        run(OsOp::ListDir, vec![text(&root)]);
        run(OsOp::Glob, vec![s(&format!("{}/*.txt", root.display()))]);
        run(OsOp::Mktemp, vec![s("tmp-"), text(&root)]);
        run(OsOp::Realpath, vec![text(&a)]);
        run(OsOp::Stat, vec![text(&a)]);
        run(OsOp::Lstat, vec![text(&soft)]);
        run(OsOp::Access, vec![text(&a)]);
        run(OsOp::Exists, vec![text(&a)]);
        run(OsOp::Chmod, vec![text(&a), n(420.0)]);
        let (uid, gid) = (field(&run(OsOp::Uid, vec![]), "uid"), field(&run(OsOp::Gid, vec![]), "gid"));
        run(OsOp::Chown, vec![text(&a), uid, gid]);
        run(OsOp::Utimes, vec![text(&a), n(1000.0), n(2000.0)]);
        run(OsOp::Chdir, vec![text(&root)]);
        run(OsOp::Cwd, vec![]);
        for path in [&moved, &hard, &soft] {
            run(OsOp::Remove, vec![text(path)]);
        }
        run(OsOp::Rmdir, vec![text(&sub)]);

        run(OsOp::Pid, vec![]);
        run(OsOp::Ppid, vec![]);
        run(OsOp::CurrentExe, vec![]);
        run(OsOp::Setenv, vec![s("ORB_CONFORMANCE_X"), s("1")]);
        run(OsOp::Getenv, vec![s("ORB_CONFORMANCE_X")]);
        run(OsOp::Unsetenv, vec![s("ORB_CONFORMANCE_X")]);
        let unset = run(OsOp::Getenv, vec![s("ORB_CONFORMANCE_X")]);
        assert_eq!(unset, object(serde_json::json!({})), "control: an unset variable answers no value");
        run(OsOp::Environ, vec![]);
        let spawned = run(OsOp::Spawn, vec![s("/bin/sh"), list(vec![s("-c"), s("exit 3")]), object(serde_json::json!({}))]);
        run(OsOp::Wait, vec![field(&spawned, "pid")]);
        let piped = run(OsOp::Spawn, vec![s("/bin/sh"), list(vec![s("-c"), s("exit 0")]), object(serde_json::json!({ "stdin": "pipe", "stdout": "pipe", "stderr": "pipe" }))]);
        assert!(["stdin", "stdout", "stderr"].iter().all(|name| matches!(field(&piped, name), Value::Number(_))), "control: piped streams answer their handles");
        run(OsOp::Wait, vec![field(&piped, "pid")]);
        let sleeper = run(OsOp::Spawn, vec![s("/bin/sh"), list(vec![s("-c"), s("exec sleep 30")]), object(serde_json::json!({}))]);
        run(OsOp::Kill, vec![field(&sleeper, "pid"), s("TERM")]);
        let killed = run(OsOp::Wait, vec![field(&sleeper, "pid")]);
        assert_eq!(field(&killed, "signal"), n(15.0));

        run(OsOp::ClockMonotonic, vec![]);
        run(OsOp::Username, vec![]);
        #[cfg(target_os = "macos")]
        run(OsOp::GroupOf, vec![s("staff")]);
        #[cfg(not(target_os = "macos"))]
        run(OsOp::GroupOf, vec![s("root")]);

        let sock = field(&run(OsOp::TcpConnect, vec![s("127.0.0.1"), n(f64::from(tcp_port))]), "sock");
        let (mut peer, _) = tcp.accept().expect("accept");
        run(OsOp::Send, vec![sock.clone(), s("cGluZw==")]);
        std::io::Write::write_all(&mut peer, b"pong").unwrap();
        run(OsOp::Recv, vec![sock.clone(), n(16.0)]);
        run(OsOp::Shutdown, vec![sock.clone()]);
        run(OsOp::Close, vec![sock]);
        let (left, right) = (
            field(&run(OsOp::UdpBind, vec![s("127.0.0.1"), n(f64::from(udp_a))]), "sock"),
            field(&run(OsOp::UdpBind, vec![s("127.0.0.1"), n(f64::from(udp_b))]), "sock"),
        );
        run(OsOp::Sendto, vec![left, s("cGluZw=="), s("127.0.0.1"), n(f64::from(udp_b))]);
        run(OsOp::Recvfrom, vec![right, n(16.0)]);

        run(OsOp::KvPut, vec![s("conformance"), s("a/1"), object(serde_json::json!({ "id": "1" }))]);
        run(OsOp::KvScan, vec![s("conformance"), s("a/")]);
        run(OsOp::KvBatch, vec![s("conformance"), list(vec![object(serde_json::json!({ "kind": "delete", "key": "a/1" }))])]);
        run(OsOp::KvDelete, vec![s("conformance"), s("a/1")]);

        let ran = ran.into_inner();
        let declared: std::collections::BTreeSet<&str> = OsOp::ALL
            .iter()
            .filter(|op| {
                orbital_core_base::language::registry::get_operator(op.name()).and_then(|o| o.effect.as_ref()).is_some_and(|e| e.produces.is_some())
            })
            .map(|op| op.name())
            .collect();
        let excused: std::collections::BTreeSet<&str> = NOT_RUN.iter().map(|(name, _)| *name).collect();
        let covered: std::collections::BTreeSet<&str> = ran.union(&excused).copied().collect();
        assert_eq!(covered, declared, "every operator that declares a success payload is run or excused");
        assert!(ran.is_disjoint(&excused), "an excused operator is not also run");
    }

    #[test]
    fn an_anchored_path_is_resolved_at_the_boot_anchor_and_checked_against_the_resolved_grant() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("real");
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::write(root.join("docs/a.md"), "ledger").unwrap();
        std::fs::write(root.join("secret.txt"), "no").unwrap();
        let handles = OsHandles {
            anchors: OsAnchors { start: Some(root.clone()), ..OsAnchors::default() },
            ..OsHandles::default()
        };
        let declared = OsGrants {
            anchored: AnchoredGrants {
                fs: vec![AnchoredFsGrant { anchor: GrantAnchor::Cwd, glob: "docs/**".into(), modes: vec![FsMode::Read] }],
                ..AnchoredGrants::default()
            },
            ..OsGrants::default()
        };
        let (grants, problems) = declared.resolve_anchors(&handles.anchors);
        assert!(problems.is_empty());
        let read = |path: &str| os_answer(OsOp::ReadFile, vec![anchored_value(serde_json::json!({"anchor": "cwd", "path": path}))], &grants, &handles);
        assert!(read("docs/a.md").is_ok());
        assert_eq!(read("secret.txt").expect_err("outside").kind, OsErrorKind::Denied, "control: outside the anchored glob");
        assert_eq!(read("../x").expect_err("climbs").kind, OsErrorKind::Denied, "edge: climbing above the anchor");
        assert_eq!(
            os_answer(OsOp::ReadFile, vec![anchored_value(serde_json::json!({"anchor": "cwd", "path": "docs/a.md"}))], &declared, &handles)
                .expect_err("unresolved")
                .kind,
            OsErrorKind::Denied,
            "control: grants never resolved at boot match nothing"
        );
        let unplaced = OsHandles::default();
        let env_read = os_answer(OsOp::ReadFile, vec![anchored_value(serde_json::json!({"anchor": {"env": "ORB_L2_NEVER_SET"}, "path": "a"}))], &grants, &unplaced);
        assert_eq!(env_read.expect_err("unset").kind, OsErrorKind::NotFound, "edge: an unset env anchor names nothing");
    }

    #[cfg(unix)]
    #[test]
    fn a_grant_declared_through_a_symlinked_package_directory_covers_its_canonical_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("real");
        let project = root.join("project");
        let store = root.join("store/pkg");
        std::fs::create_dir_all(project.join("node_modules/@scope")).unwrap();
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join("package.json"), "{}").unwrap();
        std::fs::write(root.join("store/secret.txt"), "no").unwrap();
        std::os::unix::fs::symlink(&store, project.join("node_modules/@scope/pkg")).unwrap();
        std::os::unix::fs::symlink(root.join("store/secret.txt"), project.join("node_modules/@scope/leak")).unwrap();
        let handles = OsHandles {
            anchors: OsAnchors { start: Some(project.clone()), ..OsAnchors::default() },
            ..OsHandles::default()
        };
        let declared = OsGrants {
            anchored: AnchoredGrants {
                fs: vec![AnchoredFsGrant { anchor: GrantAnchor::Cwd, glob: "node_modules/@scope/pkg/**".into(), modes: vec![FsMode::Read] }],
                ..AnchoredGrants::default()
            },
            ..OsGrants::default()
        };
        let (grants, problems) = declared.resolve_anchors(&handles.anchors);
        assert!(problems.is_empty());
        let read = |path: &str| os_answer(OsOp::ReadFile, vec![anchored_value(serde_json::json!({"anchor": "cwd", "path": path}))], &grants, &handles);
        assert!(read("node_modules/@scope/pkg/package.json").is_ok());
        assert_eq!(
            read("node_modules/@scope/leak").expect_err("link outside the grant").kind,
            OsErrorKind::Denied,
            "control: a symlink to a path no grant covers stays refused"
        );
        assert_eq!(
            read("node_modules/@scope/pkg/../leak").expect_err("sibling").kind,
            OsErrorKind::Denied,
            "edge: a sibling of the granted directory is not covered by its canonical twin"
        );
        let mut missing = declared.clone();
        missing.anchored.fs[0].glob = "node_modules/@scope/absent/**".into();
        let (grants, _) = missing.resolve_anchors(&handles.anchors);
        let absent = os_answer(OsOp::ReadFile, vec![anchored_value(serde_json::json!({"anchor": "cwd", "path": "node_modules/@scope/absent/x"}))], &grants, &handles);
        assert_eq!(absent.expect_err("absent").kind, OsErrorKind::NotFound, "edge: a grant on a path that does not exist canonicalizes its existing prefix");
    }

    #[test]
    fn a_computed_anchored_path_is_checked_against_the_narrow_glob_after_resolution() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("real");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/app.lolo"), "app").unwrap();
        std::fs::write(root.join("notes.txt"), "no").unwrap();
        let handles = OsHandles {
            anchors: OsAnchors { start: Some(root.join("src")), ..OsAnchors::default() },
            ..OsHandles::default()
        };
        let declared = OsGrants {
            anchored: AnchoredGrants {
                fs: vec![AnchoredFsGrant { anchor: GrantAnchor::Cwd, glob: "**/*.lolo".into(), modes: vec![FsMode::Read] }],
                ..AnchoredGrants::default()
            },
            ..OsGrants::default()
        };
        let (grants, problems) = declared.resolve_anchors(&handles.anchors);
        assert!(problems.is_empty());
        let read = |path: &str| os_answer(OsOp::ReadFile, vec![anchored_value(serde_json::json!({"anchor": "cwd", "path": path}))], &grants, &handles);
        assert!(read("app.lolo").is_ok());
        assert!(read("./sub/../app.lolo").is_ok(), "edge: `..` that stays under the anchor collapses");
        std::fs::write(root.join("x.lolo"), "outside").unwrap();
        assert_eq!(read("../x.lolo").expect_err("climbs").kind, OsErrorKind::Denied, "edge: a `..` escape is refused before the glob");
        let wide = OsHandles { anchors: OsAnchors { start: Some(root.clone()), ..OsAnchors::default() }, ..OsHandles::default() };
        let (wide_grants, _) = declared.resolve_anchors(&wide.anchors);
        let wide_read = |path: &str| os_answer(OsOp::ReadFile, vec![anchored_value(serde_json::json!({"anchor": "cwd", "path": path}))], &wide_grants, &wide);
        assert!(wide_read("src/app.lolo").is_ok());
        assert_eq!(wide_read("notes.txt").expect_err("not lolo").kind, OsErrorKind::Denied, "control: outside the glob");
    }

    #[test]
    fn an_anchored_glob_answers_anchor_relative_paths_the_narrow_grant_covers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("real");
        let work = root.join("work");
        for d in ["a", "b/c", "node_modules/x"] {
            std::fs::create_dir_all(work.join(d)).unwrap();
        }
        for f in ["package.json", "a/package.json", "b/c/package.json", "a/notes.txt"] {
            std::fs::write(work.join(f), "{}").unwrap();
        }
        std::fs::write(root.join("package.json"), "{}").unwrap();
        let handles = OsHandles { anchors: OsAnchors { start: Some(work.clone()), ..OsAnchors::default() }, ..OsHandles::default() };
        let declared = OsGrants {
            anchored: AnchoredGrants {
                fs: vec![AnchoredFsGrant { anchor: GrantAnchor::Cwd, glob: "**/package.json".into(), modes: vec![FsMode::Read] }],
                ..AnchoredGrants::default()
            },
            ..OsGrants::default()
        };
        let (grants, problems) = declared.resolve_anchors(&handles.anchors);
        assert!(problems.is_empty());
        let glob = |pattern: &str| os_answer(OsOp::Glob, vec![anchored_value(serde_json::json!({"anchor": "cwd", "path": pattern}))], &grants, &handles);
        let paths = |answer: Value| -> Vec<String> {
            let Value::Object(map) = answer else { panic!("{answer:?}") };
            let Some(Value::Array(items)) = map.get("paths") else { panic!("{map:?}") };
            items.as_boxed().expect("paths are boxed").iter().map(|v| match v { Value::String(s) => s.to_string(), other => panic!("{other:?}") }).collect()
        };
        assert_eq!(paths(glob("*/package.json").expect("depth 1")), ["a/package.json"]);
        assert_eq!(paths(glob("**/*").expect("deep")), ["a/package.json", "b/c/package.json", "package.json"], "control: matches the grant does not cover are dropped");
        assert_eq!(paths(glob("*/*.txt").expect("ungranted")), Vec::<String>::new(), "control: nothing granted matches");
        assert_eq!(glob("../*").expect_err("climbs").kind, OsErrorKind::Denied, "edge: a glob climbing above the anchor");
        assert_eq!(glob("a/../../*").expect_err("climbs").kind, OsErrorKind::Denied, "edge: a `..` escape inside the pattern");
        let plain = os_answer(OsOp::Glob, vec![Value::string(format!("{}/*/package.json", work.display()))], &grants, &handles);
        assert_eq!(plain.expect_err("plain").kind, OsErrorKind::Denied, "control: a plain pattern still needs read on its prefix");
        let unset = os_answer(OsOp::Glob, vec![anchored_value(serde_json::json!({"anchor": {"env": "ORB_L2_NEVER_SET"}, "path": "*"}))], &grants, &OsHandles::default());
        assert_eq!(unset.expect_err("unset").kind, OsErrorKind::NotFound, "edge: an unset env anchor names nothing");
    }

    #[test]
    fn an_unset_or_empty_env_anchored_spawn_command_is_not_found() {
        let anchors = OsAnchors {
            exe_dir: Some("/opt/orb".into()),
            env: EnvSnapshot::from_pairs([("ORB_L19_EMPTY".to_string(), String::new()), ("ORB_L19_RELATIVE".to_string(), "bin/tool".to_string())]),
            ..OsAnchors::default()
        };
        let unset = anchored_value(serde_json::json!({"anchor": {"env": "ORB_L18_NEVER_SET"}}));
        let e = resolve_anchored_args(OsOp::Spawn, &[unset, Value::array(Vec::new())], &anchors).expect_err("unset");
        assert_eq!(e.kind, OsErrorKind::NotFound);
        let empty = anchored_value(serde_json::json!({"anchor": {"env": "ORB_L19_EMPTY"}}));
        let e = resolve_anchored_args(OsOp::Spawn, &[empty, Value::array(Vec::new())], &anchors).expect_err("empty");
        assert_eq!(e.kind, OsErrorKind::NotFound, "an empty value names nothing either");
        let relative = anchored_value(serde_json::json!({"anchor": {"env": "ORB_L19_RELATIVE"}}));
        let e = resolve_anchored_args(OsOp::Spawn, &[relative, Value::array(Vec::new())], &anchors).expect_err("relative");
        assert_eq!(e.kind, OsErrorKind::Denied, "control: a relative value is refused");
        let beside = anchored_value(serde_json::json!({"anchor": "exe-dir", "path": "bun"}));
        let args = resolve_anchored_args(OsOp::Spawn, &[beside, Value::array(Vec::new())], &anchors).expect("control: a set anchor resolves");
        assert_eq!(args[0], Value::string("/opt/orb/bun"));
    }

    #[cfg(unix)]
    fn tool_script(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn spawn_args(command: Value) -> Vec<Value> {
        vec![command, Value::array(Vec::new()), from_json_value(&(serde_json::json!({ "stdin": "null", "stdout": "null", "stderr": "null" }))).unwrap()]
    }

    #[cfg(unix)]
    #[test]
    fn a_declared_bare_command_runs_the_path_resolved_at_boot_even_after_the_path_or_the_file_changes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (a, b) = (dir.path().canonicalize().unwrap().join("a"), dir.path().canonicalize().unwrap().join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let first = tool_script(&a, "l113tool");
        tool_script(&b, "l113tool");
        let anchors = OsAnchors {
            env: EnvSnapshot::from_pairs([("PATH".to_string(), format!("{}:{}", a.display(), b.display()))]),
            ..OsAnchors::default()
        };
        let handles = OsHandles { anchors, ..OsHandles::default() };
        let declared = OsGrants { exec: vec!["l113tool".to_string()], ..OsGrants::default() };
        let (grants, problems) = declared.resolve_anchors(&handles.anchors);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(grants.exec, [first.to_str().unwrap().to_string()], "the grant is the resolved absolute path, not the bare name");
        assert!(os_answer(OsOp::Spawn, spawn_args(Value::string("l113tool")), &grants, &handles).is_ok(), "the bare name spawns the snapshot path, not this process's PATH");
        std::fs::remove_file(&first).unwrap();
        let after = os_answer(OsOp::Spawn, spawn_args(Value::string("l113tool")), &grants, &handles).expect_err("the removed file is not replaced by a later lookup");
        assert_ne!(after.kind, OsErrorKind::Denied, "{}", after.message);
        assert!(!after.message.contains(&b.display().to_string()), "{}", after.message);
        let undeclared = os_answer(OsOp::Spawn, spawn_args(Value::string("sh")), &grants, &handles).expect_err("an undeclared name is not granted");
        assert_eq!(undeclared.kind, OsErrorKind::Denied, "control: only declared names run");
    }

    #[cfg(unix)]
    #[test]
    fn a_declared_bare_command_that_did_not_resolve_at_boot_is_refused_naming_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().unwrap();
        let anchors = OsAnchors { env: EnvSnapshot::from_pairs([("PATH".to_string(), root.display().to_string())]), ..OsAnchors::default() };
        let handles = OsHandles { anchors, ..OsHandles::default() };
        let declared = OsGrants { exec: vec!["l113missing".to_string()], ..OsGrants::default() };
        let (grants, problems) = declared.resolve_anchors(&handles.anchors);
        assert!(grants.exec.is_empty());
        assert!(problems.iter().any(|p| p.path == "exec[0]" && p.message.contains("l113missing")), "{problems:?}");
        let refused = os_answer(OsOp::Spawn, spawn_args(Value::string("l113missing")), &grants, &handles).expect_err("unavailable");
        assert_eq!(refused.kind, OsErrorKind::NotFound);
        assert!(refused.message.contains("l113missing"), "{}", refused.message);
        tool_script(&root, "l113missing");
        let late = os_answer(OsOp::Spawn, spawn_args(Value::string("l113missing")), &grants, &handles).expect_err("a file that appears after boot changes nothing");
        assert_eq!(late.kind, OsErrorKind::NotFound, "{}", late.message);
    }

    #[cfg(unix)]
    #[test]
    fn the_exe_anchor_names_the_running_binary_and_spawns_it_only_under_an_exe_grant() {
        let exe = std::env::current_exe().unwrap();
        let handles = OsHandles { anchors: OsAnchors { exe: Some(exe.clone()), ..OsAnchors::default() }, ..OsHandles::default() };
        let declared = OsGrants {
            anchored: orbital_core_base::os_grants::AnchoredGrants {
                exec: vec![orbital_core_base::os_grants::AnchoredExec { anchor: GrantAnchor::Exe, path: None }],
                ..Default::default()
            },
            ..OsGrants::default()
        };
        let (grants, problems) = declared.resolve_anchors(&handles.anchors);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(grants.exec, [exe.to_str().unwrap().to_string()]);
        let command = anchored_value(serde_json::json!({"anchor": "exe"}));
        let resolved = resolve_anchored_args(OsOp::Spawn, &spawn_args(command.clone()), &handles.anchors).unwrap();
        assert_eq!(resolved[0], Value::string(exe.to_str().unwrap()));
        let mut args = spawn_args(command.clone());
        args[1] = from_json_value(&(serde_json::json!(["--list"]))).unwrap();
        assert!(os_answer(OsOp::Spawn, args, &grants, &handles).is_ok());
        let ungranted = os_answer(OsOp::Spawn, spawn_args(command), &OsGrants::default(), &handles).expect_err("no exec grant");
        assert_eq!(ungranted.kind, OsErrorKind::Denied, "control: the anchor alone grants nothing");
        let unknown = resolve_anchored_args(OsOp::Spawn, &spawn_args(anchored_value(serde_json::json!({"anchor": "exe"}))), &OsAnchors::default());
        assert!(unknown.is_err(), "a host that cannot name its executable resolves nothing");
    }

    #[cfg(unix)]
    #[test]
    fn a_spawn_that_sets_path_needs_an_env_grant_for_it() {
        let handles = OsHandles::default();
        let with_env = |value: &str| {
            let mut args = spawn_args(Value::string("/bin/sh"));
            args[2] = from_json_value(&(serde_json::json!({ "stdin": "null", "stdout": "null", "stderr": "null", "env": { "PATH": value } }))).unwrap();
            args
        };
        let bare = OsGrants { exec: vec!["/bin/sh".to_string()], ..OsGrants::default() };
        let refused = os_answer(OsOp::Spawn, with_env("/usr/bin"), &bare, &handles).expect_err("PATH ungranted");
        assert_eq!(refused.kind, OsErrorKind::Denied);
        assert!(refused.message.contains("PATH"), "{}", refused.message);
        let granted = OsGrants { env: vec!["PATH".to_string()], ..bare.clone() };
        assert!(os_answer(OsOp::Spawn, with_env("/usr/bin"), &granted, &handles).is_ok());
        let mut other = with_env("x");
        other[2] = from_json_value(&(serde_json::json!({ "stdin": "null", "stdout": "null", "stderr": "null", "env": { "L113_PLAIN": "x" } }))).unwrap();
        assert!(os_answer(OsOp::Spawn, other, &bare, &handles).is_ok(), "control: another literal variable needs no grant");
    }

    #[test]
    fn an_env_anchored_port_is_the_boot_value_as_a_number() {
        let anchors = OsAnchors { env: EnvSnapshot::from_pairs([("PORT".to_string(), "8080".to_string()), ("BAD".to_string(), "x".to_string())]), ..OsAnchors::default() };
        let port = anchored_value(serde_json::json!({"anchor": {"env": "PORT"}}));
        let args = resolve_anchored_args(OsOp::TcpListen, &[Value::string("127.0.0.1"), port.clone()], &anchors).unwrap();
        assert_eq!(args[1], Value::Number(8080.0));
        assert_eq!(resolve_anchored_args(OsOp::Getenv, &[port.clone()], &anchors).unwrap()[0], port, "control: not a net or path position");
        let bad = anchored_value(serde_json::json!({"anchor": {"env": "BAD"}}));
        assert!(resolve_anchored_args(OsOp::TcpListen, &[Value::string("h"), bad], &anchors).is_err());
    }

    #[test]
    fn with_no_host_every_op_is_unsupported() {
        for op in OsOp::ALL {
            match answer_os(None, &ask(*op)) {
                IoAnswer::Os(Err(error)) => {
                    assert_eq!(error.kind, OsErrorKind::Unsupported, "G-CROSS-469: no host cannot answer, which is not a grant refusal: {}", op.name());
                    assert!(error.message.contains("no os host configured"));
                    assert!(error.message.starts_with(op.name()));
                }
                other => panic!("{} answered {other:?}", op.name()),
            }
        }
    }

    #[test]
    fn a_request_that_is_not_an_os_ask_is_not_answered_as_one() {
        let request = IoRequest::Random { bytes: 1 };
        assert!(!matches!(answer_os(None, &request), IoAnswer::Os(_)));
        with_host(|host| assert!(!matches!(answer_os(Some(host), &request), IoAnswer::Os(_))));
    }

    #[test]
    fn every_op_belongs_to_exactly_one_family_in_contract_order() {
        let mut counts = [0usize; 13];
        for op in OsOp::ALL {
            let slot = match family_of(*op) {
                OsFamily::Fs => 0,
                OsFamily::Process => 1,
                OsFamily::Net => 2,
                OsFamily::Sys => 3,
                OsFamily::Kv => 4,
                OsFamily::Dev => 5,
                OsFamily::Mem => 6,
                OsFamily::Kernel => 7,
                OsFamily::Ffi => 8,
                OsFamily::Gpu => 9,
                OsFamily::Proc => 10,
                OsFamily::Sched => 11,
                OsFamily::Clock => 12,
            };
            counts[slot] += 1;
        }
        assert_eq!(counts.iter().sum::<usize>(), OsOp::ALL.len());
        assert_eq!(counts, [32, 18, 12, 32, 5, 4, 2, 1, 1, 11, 1, 1, 1]);
    }

    #[test]
    fn family_membership_follows_the_contract() {
        for op in [
            OsOp::ReadFile,
            OsOp::Close,
            OsOp::WatchFiles,
            OsOp::Utimes,
            OsOp::Cwd,
        ] {
            assert_eq!(family_of(op), OsFamily::Fs, "{}", op.name());
        }
        for op in [
            OsOp::Spawn,
            OsOp::CurrentExe,
            OsOp::Getenv,
            OsOp::WatchEnv,
            OsOp::StdinRead,
            OsOp::TtySize,
        ] {
            assert_eq!(family_of(op), OsFamily::Process, "{}", op.name());
        }
        for op in [
            OsOp::TcpListen,
            OsOp::DnsResolve,
            OsOp::Shutdown,
            OsOp::WatchPort,
        ] {
            assert_eq!(family_of(op), OsFamily::Net, "{}", op.name());
        }
        for op in [
            OsOp::ClockMonotonic,
            OsOp::Username,
            OsOp::WatchCron,
            OsOp::Hostname,
            OsOp::Hibernate,
        ] {
            assert_eq!(family_of(op), OsFamily::Sys, "{}", op.name());
        }
    }

    #[test]
    fn a_hosted_process_answers_every_device_call_unsupported() {
        with_host(|host| {
            for (op, args) in [
                (OsOp::MmioRead, vec![Value::Number(150994944.0), Value::Number(24.0), Value::Number(4.0)]),
                (OsOp::MmioWrite, vec![Value::Number(150994944.0), Value::Number(0.0), Value::Number(1.0), Value::Number(65.0)]),
                (OsOp::IrqWait, vec![Value::Number(33.0)]),
                (OsOp::IrqAck, vec![Value::Number(33.0)]),
            ] {
                let request = IoRequest::Os { op, args, key: Some("k".into()), site: None, principal: None, orbital: None };
                let IoAnswer::Os(Err(error)) = answer_os(Some(host), &request) else { panic!("{} must fail", op.name()) };
                assert_eq!(error.kind, OsErrorKind::Unsupported, "{}", op.name());
                assert!(error.message.contains("no devices"), "{}", error.message);
            }
        });
        let request = IoRequest::Os { op: OsOp::IrqWait, args: vec![Value::Number(33.0)], key: None, site: None, principal: None, orbital: None };
        let IoAnswer::Os(Err(error)) = answer_os(None, &request) else { panic!("no host must refuse") };
        assert_eq!(error.kind, OsErrorKind::Unsupported, "control: no host answers before any device question");
        assert!(error.message.contains("no os host configured"), "control: the hostless answer, not the device one: {}", error.message);
    }

    #[test]
    fn closing_an_unknown_handle_is_closed_not_unsupported() {
        with_host(|host| {
            let request = IoRequest::Os {
                op: OsOp::Close,
                args: vec![Value::Number(99.0)],
                key: None,
                site: None, principal: None, orbital: None
            };
            match answer_os(Some(host), &request) {
                IoAnswer::Os(Err(error)) => assert_eq!(error.kind, OsErrorKind::Closed),
                other => panic!("{other:?}"),
            }
        });
    }

    #[test]
    fn fds_and_sockets_draw_from_one_sequence_starting_after_stdio() {
        let handles = OsHandles::default();
        let a = handles.fs.fds.insert(fs::FdEntry::File(
            std::fs::File::open(concat!(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."), "/Cargo.toml")).expect("open"),
        ));
        let b = handles.net.socks.insert(net::SockEntry::Datagram(
            std::net::UdpSocket::bind("127.0.0.1:0").expect("bind"),
        ));
        assert_eq!(a, FIRST_HANDLE_ID);
        assert_eq!(b, FIRST_HANDLE_ID + 1);
        assert!(handles.fs.fds.contains(a) && !handles.fs.fds.contains(b));
        assert!(handles.net.socks.contains(b) && !handles.net.socks.contains(a));
        handles.close_all();
        assert!(!handles.fs.fds.contains(a) && !handles.net.socks.contains(b));
    }

    /// Installs another answerer on its own handles while being closed.
    struct ReinstallsOnClose(std::sync::Weak<OsHandles>);

    impl orbital_core_base::gpu::GpuAnswerer for ReinstallsOnClose {
        fn answer(&self, _: OsOp, _: &[Value]) -> Result<Value, orbital_core_base::os::OsError> {
            Ok(Value::Null)
        }

        fn close_all(&self) {
            if let Some(handles) = self.0.upgrade() {
                handles.install_gpu(Arc::new(ReinstallsOnClose(std::sync::Weak::new())));
            }
        }
    }

    #[test]
    fn closing_all_calls_the_gpu_answerer_outside_the_lock() {
        let handles = Arc::new(OsHandles::default());
        handles.install_gpu(Arc::new(ReinstallsOnClose(Arc::downgrade(&handles))));
        let first = handles.gpu_answerer().expect("installed");
        let (done, closed) = std::sync::mpsc::channel();
        let closing = Arc::clone(&handles);
        std::thread::spawn(move || {
            closing.close_all();
            let _ = done.send(());
        });
        closed.recv_timeout(std::time::Duration::from_secs(5)).expect("the answerer was closed under the slot's lock");
        assert!(handles.gpu_answerer().is_some_and(|next| !Arc::ptr_eq(&next, &first)));
    }

    #[test]
    fn a_slab_removes_and_reaches_entries_by_id() {
        let slab: HandleSlab<u8> = HandleSlab::new(Arc::new(AtomicI64::new(FIRST_HANDLE_ID)));
        let id = slab.insert(7);
        assert_eq!(slab.with(id, |v| *v), Some(7));
        assert_eq!(slab.with(id + 1, |v| *v), None);
        assert_eq!(slab.remove(id), Some(7));
        assert_eq!(slab.remove(id), None);
        assert_eq!(slab.insert(8), id + 1);
    }
}
