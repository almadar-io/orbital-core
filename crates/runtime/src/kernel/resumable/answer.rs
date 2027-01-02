//! Answering asks and driving a dispatch on blocking and concurrent hosts.

use super::*;
use super::hosts::unprovided;

/// `bytes` of operating-system CSPRNG output, from the same source as [`fresh_entropy`] on every build (the browser's
/// `crypto.getRandomValues` on wasm).
#[cfg(feature = "std")]
pub(super) fn os_random(bytes: u32) -> Result<Vec<u8>, String> {
    orbital_core_base::machine_facts::note_taken();
    let mut buf = vec![0u8; bytes as usize];
    getrandom::getrandom(&mut buf).map_err(|e| format!("random: {e}"))?;
    Ok(buf)
}

#[cfg(not(feature = "std"))]
pub(super) fn os_random(_bytes: u32) -> Result<Vec<u8>, String> {
    Err("random: this build has no operating-system entropy".to_string())
}

/// Thirty-two bytes of fresh operating-system entropy for a sealed operator. Drawn by the kernel, never journaled.
#[cfg(feature = "std")]
pub(crate) fn fresh_entropy() -> Result<[u8; 32], String> {
    orbital_core_base::machine_facts::note_taken();
    let mut seed = [0u8; 32];
    getrandom::getrandom(&mut seed).map_err(|e| format!("entropy: {e}"))?;
    Ok(seed)
}

#[cfg(not(feature = "std"))]
pub(crate) fn fresh_entropy() -> Result<[u8; 32], String> {
    Err("entropy: this build has no operating-system entropy".to_string())
}

/// `cancel-call` of a deferred keyed `os/` call: its pending completion is dropped, so its outcome never fires a route.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub(crate) fn os_completion_cancelled(host: &PortHost<'_>, key: &str) -> bool {
    host.os.is_some_and(|os| os.handles.cancel_completion(key))
}

#[cfg(any(target_arch = "wasm32", not(feature = "std")))]
pub(crate) fn os_completion_cancelled(_host: &PortHost<'_>, _key: &str) -> bool {
    false
}

/// An [`IoRequest::Os`] answered by the native answerer; wasm hosts answer `Os` themselves.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub(super) fn answer_os_host(host: Option<&PortHost<'_>>, request: &IoRequest) -> IoAnswer {
    crate::os_host::answer_os(host.and_then(|h| h.os), request)
}

#[cfg(any(target_arch = "wasm32", not(feature = "std")))]
pub(super) fn answer_os_host(_host: Option<&PortHost<'_>>, _request: &IoRequest) -> IoAnswer {
    IoAnswer::Os(Err(OsError::new(OsErrorKind::Unsupported, "os: the host must answer Os")))
}

/// Answer a `Secret` / `SecretSet` / `Random` / `Os` / `CredentialStatus` / `CredentialForget` ask with `host`.
pub fn answer_ports(host: Option<&PortHost<'_>>, request: &IoRequest) -> IoAnswer {
    answer_ports_at(host, None, request)
}

/// [`answer_ports`] with `Clock` read from the kernel's configured `clock` when it has one, the wall clock otherwise.
pub(super) fn answer_ports_at(host: Option<&PortHost<'_>>, clock: Option<&crate::config::DispatchClock>, request: &IoRequest) -> IoAnswer {
    match (request, host) {
        (IoRequest::PageFacts { .. }, _) => IoAnswer::PageFacts(Ok(PageFacts {
            available: false,
            hostname: String::new(),
            referrer: String::new(),
            screen_width: None,
            href: String::new(),
        })),
        (IoRequest::Prompt { .. }, _) => IoAnswer::Prompt(Err(ModelFailure::new(ModelFailureKind::Unconfigured, unprovided(request).message))),
        (IoRequest::Embed { .. }, _) => IoAnswer::Embed(Err(ModelFailure::new(ModelFailureKind::Unconfigured, unprovided(request).message))),
        (IoRequest::Tab { .. }, _) => IoAnswer::Tab(Err(TabFailure::new(TabFailureKind::Unavailable, unprovided(request).message))),
        (IoRequest::Secret { name, principal }, Some(host)) => {
            IoAnswer::Secret(host.secrets.secret_of(name, principal.as_deref()).map(|value| value.map(Secret::new)))
        }
        (IoRequest::Secret { .. }, None) => IoAnswer::Secret(Err(unprovided(request).message)),
        (
            IoRequest::SecretSet {
                name,
                value,
                ttl_ms,
                principal,
            },
            Some(host),
        ) => IoAnswer::SecretSet(host.secrets.store_secret_of(name, value.expose(), *ttl_ms, principal.as_deref())),
        (IoRequest::SecretSet { .. }, None) => IoAnswer::SecretSet(Err(unprovided(request).message)),
        (IoRequest::SecretRotate { name, value, principal }, Some(host)) => {
            IoAnswer::SecretRotate(host.secrets.rotate_secret_of(name, value.expose(), principal.as_deref()))
        }
        (IoRequest::SecretRotate { .. }, None) => IoAnswer::SecretRotate(Err(unprovided(request).message)),
        (IoRequest::Random { bytes }, _) => IoAnswer::Random(os_random(*bytes).map(Secret::new)),
        (IoRequest::Sealed { op, .. }, _) => {
            IoAnswer::Sealed(Err(format!("{op}: a sealed operator is answered by the kernel, never by a host")))
        }
        (IoRequest::Clock, _) => IoAnswer::Clock(Ok(match clock {
            Some(clock) => clock() as i64,
            None => {
                orbital_core_base::machine_facts::note_taken();
                orbital_core_base::time_util::now_millis()
            }
        })),
        (IoRequest::Os { .. }, _) => answer_os_host(host, request),
        (IoRequest::CredentialStatus { name, principal }, Some(host)) => {
            IoAnswer::CredentialStatus(host.secrets.secret_of(name, principal.as_deref()).and_then(|value| {
                let connected = crate::secret_source::credential_status_connected(
                    value.as_deref(),
                    principal.as_deref(),
                );
                let label = if connected { host.secrets.label_of(name, principal.as_deref())? } else { None };
                Ok(crate::credential_admin::CredentialStanding { connected, label })
            }))
        }
        (IoRequest::CredentialForget { name, principal }, Some(host)) => {
            IoAnswer::CredentialForget(host.secrets.forget_of(name, principal.as_deref()))
        }
        (IoRequest::CredentialConnect { grant }, Some(host)) => IoAnswer::CredentialConnect(host.secrets.connect_of(grant)),
        (IoRequest::CredentialConnect { .. }, None) => IoAnswer::CredentialConnect(Err(
            crate::credential_admin::ConnectFailure::new(
                crate::credential_admin::ConnectFailureKind::Unavailable,
                crate::credential_admin::NO_CONNECT,
            ),
        )),
        (IoRequest::Deliver { envelope, .. }, _) => IoAnswer::Deliver(Err(DeliverRefusal {
            kind: DeliverRefusalKind::Down,
            id: envelope.id.clone(),
        })),
        (IoRequest::CredentialStatus { .. }, None) => IoAnswer::CredentialStatus(Err(unprovided(request).message)),
        (IoRequest::CredentialForget { .. }, None) => IoAnswer::CredentialForget(Err(unprovided(request).message)),
        (IoRequest::CredentialEnvTails { names }, Some(host)) => IoAnswer::CredentialEnvTails(host.secrets.credential_env_tails(names)),
        (IoRequest::CredentialEnvTails { .. }, None) => IoAnswer::CredentialEnvTails(Ok(crate::credential_admin::EnvTails::Unsupported)),
        (IoRequest::CredentialStoreList, Some(host)) => IoAnswer::CredentialStoreList(host.secrets.credential_store_list()),
        (IoRequest::CredentialStoreRead { name }, Some(host)) => {
            IoAnswer::CredentialStoreRead(host.secrets.credential_store_read(name).map(|value| value.map(Secret::new)))
        }
        (IoRequest::CredentialStoreWrite { service, name, value }, Some(host)) => {
            IoAnswer::CredentialStoreWrite(host.secrets.credential_store_write(service, name, value.expose()))
        }
        (IoRequest::CredentialStoreRemove { name }, Some(host)) => {
            IoAnswer::CredentialStoreRemove(host.secrets.credential_store_remove(name))
        }
        (IoRequest::CredentialStoreRotate, Some(host)) => IoAnswer::CredentialStoreRotate(host.secrets.credential_store_rotate()),
        (IoRequest::CredentialModeRead, Some(host)) => IoAnswer::CredentialModeRead(host.secrets.credential_mode()),
        (IoRequest::CredentialModeWrite { mode }, Some(host)) => {
            IoAnswer::CredentialModeWrite(host.secrets.set_credential_mode(mode))
        }
        (IoRequest::CredentialStoreList, None) => IoAnswer::CredentialStoreList(Err(unprovided(request).message)),
        (IoRequest::CredentialStoreRead { .. }, None) => IoAnswer::CredentialStoreRead(Err(unprovided(request).message)),
        (IoRequest::CredentialStoreWrite { .. }, None) => IoAnswer::CredentialStoreWrite(Err(unprovided(request).message)),
        (IoRequest::CredentialStoreRemove { .. }, None) => IoAnswer::CredentialStoreRemove(Err(unprovided(request).message)),
        (IoRequest::CredentialStoreRotate, None) => IoAnswer::CredentialStoreRotate(Err(unprovided(request).message)),
        (IoRequest::CredentialModeRead, None) => IoAnswer::CredentialModeRead(Err(unprovided(request).message)),
        (IoRequest::CredentialModeWrite { .. }, None) => IoAnswer::CredentialModeWrite(Err(unprovided(request).message)),
        (IoRequest::CancelCall { .. }, _) => IoAnswer::Cancelled(Ok(())),
        _ => IoAnswer::Service(Err("not an HTTP request".to_string())),
    }
}


/// Answer each [`Progress::Await`] on the spot with `answer` until the dispatch is done: the adapter
/// that lets a blocking host run the resumable code path.
pub fn drive_blocking(
    kernel: &crate::kernel::RuntimeKernel,
    progress: Progress<DispatchOutcomes>,
    answer: &dyn Fn(&IoRequest) -> IoAnswer,
) -> Result<DispatchOutcomes, DispatchError> {
    drive_with(kernel, progress, |_, requests| {
        requests
            .iter()
            .map(|p| IoReply { id: p.id, answer: answer(&p.request) })
            .collect()
    })
}

#[cfg(feature = "std")]
/// [`drive_blocking`] for a host whose answerer is `Sync`: the keyed `call-service` requests of one step run on
/// scoped threads at the same time (EXEC-QUEUE-8) and every other request is answered in order on this thread.
pub fn drive_concurrent(
    kernel: &crate::kernel::RuntimeKernel,
    progress: Progress<DispatchOutcomes>,
    answer: &(dyn Fn(&IoRequest) -> IoAnswer + Sync),
) -> Result<DispatchOutcomes, DispatchError> {
    drive_with(kernel, progress, |_, requests| answer_batch(requests, answer))
}

/// [`drive_blocking`] for a host that answers as the work the kernel hands it: each answer is given the [`crate::kernel::Answering`]
/// it runs under, so a dispatch the host sends meanwhile names it ([`crate::kernel::Turn::answering`]).
pub fn drive_asked(
    kernel: &crate::kernel::RuntimeKernel,
    progress: Progress<DispatchOutcomes>,
    answer: &dyn Fn(&crate::kernel::Answering, &IoRequest) -> IoAnswer,
) -> Result<DispatchOutcomes, DispatchError> {
    drive_with(kernel, progress, |ask, requests| requests.iter().map(|p| IoReply { id: p.id, answer: answer(ask, &p.request) }).collect())
}

#[cfg(feature = "std")]
/// One run of one kind in a batch of pending asks.
pub(crate) enum AskRun {
    /// Answered by the driver's answerer.
    Answered(Vec<PendingRequest>),
    /// Started by the driver as later work, not waited for before the next run is handed out.
    Later(Vec<PendingRequest>),
}

/// The one order a batch's asks are started in: ask index ascending (the spec names no other), cut into runs of one kind.
pub(crate) fn ask_runs(requests: Vec<PendingRequest>) -> Vec<AskRun> {
    let mut runs = Vec::new();
    for pending in requests {
        let later = pending.request.is_later_work();
        match runs.last_mut() {
            Some(AskRun::Later(run)) if later => run.push(pending),
            Some(AskRun::Answered(run)) if !later => run.push(pending),
            _ if later => runs.push(AskRun::Later(vec![pending])),
            _ => runs.push(AskRun::Answered(vec![pending])),
        }
    }
    runs
}

/// Answer one step's pending requests in ask order: each keyed `call-service` started on its own scoped thread, the rest
/// answered on the calling thread. The replies keep the order of `requests`; the kernel matches them by id.
pub fn answer_batch(
    requests: &[PendingRequest],
    answer: &(dyn Fn(&IoRequest) -> IoAnswer + Sync),
) -> Vec<IoReply> {
    #[allow(clippy::disallowed_methods)] // host answers to keyed call-service asks overlap (EXEC-QUEUE-8); no kernel step runs here
    std::thread::scope(|scope| {
        let handed: Vec<_> = requests
            .iter()
            .map(|p| {
                if matches!(p.request, IoRequest::CallService { key: Some(_), .. }) {
                    return Err(scope.spawn(move || answer(&p.request)));
                }
                let started = orbital_core_base::time_util::instant_now();
                let answered = answer(&p.request);
                tracing::debug!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, request = ?std::mem::discriminant(&p.request), ms = started.elapsed().as_millis() as u64, deferred = matches!(answered, IoAnswer::ServiceDeferred), "host ask answered");
                Ok(answered)
            })
            .collect();
        requests
            .iter()
            .zip(handed)
            .map(|(p, handed)| IoReply {
                id: p.id,
                answer: handed.unwrap_or_else(|handle| {
                    handle.join().unwrap_or_else(|_| IoAnswer::Service(Err("the call-service answerer panicked".to_string())))
                }),
            })
            .collect()
    })
}

pub(super) fn drive_with(
    kernel: &crate::kernel::RuntimeKernel,
    mut progress: Progress<DispatchOutcomes>,
    mut serve: impl FnMut(&crate::kernel::Answering, &[PendingRequest]) -> Vec<IoReply>,
) -> Result<DispatchOutcomes, DispatchError> {
    let mut spare: Option<crate::kernel::Turn<'_>> = None;
    loop {
        match progress {
            Progress::Done(outcomes) => return Ok(outcomes),
            Progress::Await { continuation, requests } => {
                // Resuming a run still parked on kernel work would only spin, and a turn may not wait for it.
                if requests.is_empty() && crate::kernel::scheduler::in_turn() && !crate::kernel::RuntimeKernel::parked_reply_ready(&continuation) {
                    return Err(DispatchError::Kernel(crate::kernel::scheduler::serve::self_wait("a dispatch driven inside a turn and parked on a reply")));
                }
                // This driver has no mailbox to park in: refused before the ask is made, or it runs while reported failed.
                if crate::kernel::scheduler::in_turn() && requests.iter().any(|p| !p.request.answers_without_io()) {
                    return Err(DispatchError::Kernel(crate::kernel::scheduler::serve::self_wait("a dispatch driven inside a turn with an ask it would wait on")));
                }
                let by = spare.take().unwrap_or_else(|| kernel.turn(Arc::clone(&kernel.answer_context)));
                let (answering, registered) = asking(&by, &continuation);
                let replies = if requests.iter().any(|p| p.request.is_later_work()) {
                    served_and_started(kernel, &by, &continuation, &answering, ask_runs(requests), &mut serve)
                } else {
                    served(&by, &continuation, &answering, &requests, &mut serve)
                };
                drop(registered);
                match continuation.host_hold.as_ref().and_then(|hold| hold.answering_of(continuation.dispatch_id())) {
                    Some(held) => {
                        let by = by.answering(&held);
                        progress = kernel.resume_as(&by, continuation, replies)?;
                    }
                    None => {
                        progress = kernel.resume_as(&by, continuation, replies)?;
                        spare = Some(by);
                    }
                }
            }
        }
    }
}

/// The replies to `runs`, started in order: an answered run through `serve`, each later ask started and waited for only
/// once every run has been handed out.
fn served_and_started(
    kernel: &crate::kernel::RuntimeKernel,
    by: &crate::kernel::Turn<'_>,
    continuation: &DispatchContinuation,
    answering: &crate::kernel::Answering,
    runs: Vec<AskRun>,
    serve: &mut impl FnMut(&crate::kernel::Answering, &[PendingRequest]) -> Vec<IoReply>,
) -> Vec<IoReply> {
    let steps: Vec<(bool, &[PendingRequest])> = runs
        .iter()
        .flat_map(|run| match run {
            AskRun::Answered(run) => vec![(false, run.as_slice())],
            AskRun::Later(run) => run.chunks(1).map(|one| (true, one)).collect(),
        })
        .collect();
    let serve = std::cell::RefCell::new(serve);
    let landed = super::GuestWorkOnce::start_and_serve(
        kernel,
        &steps,
        |&(later, asks), done: Box<dyn FnOnce(Result<Vec<IoReply>, IoAnswer>) + Send>| match asks {
            [pending] if later && !matches!(pending.request, IoRequest::Os { .. }) => {
                let id = pending.id;
                pending.request.start_guest_work(answering, Box::new(move |answer| done(Ok(vec![IoReply { id, answer }]))));
            }
            _ => done(Ok(served(by, continuation, answering, asks, &mut **serve.borrow_mut()))),
        },
        |diverged| {
            Err(IoAnswer::Substrate(Err(diverged.map_or_else(super::GuestWorkOnce::unanswered, |e| crate::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Invalid, e.to_string())))))
        },
    );
    steps
        .iter()
        .zip(landed)
        .flat_map(|(&(_, asks), answered)| answered.unwrap_or_else(|failed| asks.iter().map(|p| IoReply { id: p.id, answer: failed.clone() }).collect()))
        .collect()
}

/// The answer one parked step's asks are made under, registered with the asking process while the guard lives.
fn asking(by: &crate::kernel::Turn<'_>, continuation: &DispatchContinuation) -> (crate::kernel::Answering, Option<crate::kernel::owners::HostAnswering>) {
    let held = continuation.host_hold.as_ref().and_then(|hold| hold.ask());
    let (ask, registered) = match held {
        Some(ask) => (ask, None),
        None => {
            let ask = crate::kernel::AskId::mint();
            let registered = by.answering_host(ask.clone());
            (ask, registered)
        }
    };
    (crate::kernel::Answering::of(ask, continuation.dispatch_id(), by.own_mailbox().map(|mailbox| mailbox.pool), false), registered)
}

/// The host's replies to one parked step's `requests`, for a blocking driver.
fn served(
    by: &crate::kernel::Turn<'_>,
    continuation: &DispatchContinuation,
    answering: &crate::kernel::Answering,
    requests: &[PendingRequest],
    serve: &mut impl FnMut(&crate::kernel::Answering, &[PendingRequest]) -> Vec<IoReply>,
) -> Vec<IoReply> {
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    by.schedule_point("asks-out");
    let _unwound = by.answer_unwound(continuation.dispatch_id());
    serve(answering, requests)
}

/// What one scheduler turn of a cascade came to (P5-1b).
pub(crate) enum Turn {
    Ended(Result<DispatchOutcomes, DispatchError>),
    /// The turn spent its budget at a unit boundary: the dispatch goes on as its owner's next turn.
    Yielded(DispatchContinuation),
    /// The dispatch waits on a store call's reply and its turn, armed to park, ended there (P5-4): it goes on as its
    /// owner's next turn once the reply has landed.
    Parked(DispatchContinuation),
}

/// What [`drive_turn_asking`] came to: one scheduler turn's end, or the host's requests a turn that may not answer them
/// stopped on.
pub(crate) enum Asking {
    Turn(Turn),
    /// The dispatch waits on the host's answers to these requests; it resumes with them.
    Asked(DispatchContinuation, Vec<PendingRequest>),
}

/// One scheduler turn's drive, until the dispatch ends or the turn's budget is spent at a unit boundary
/// ([`crate::kernel::scheduler::TurnBudget`]). A step's requests are not answered here but handed back as
/// [`Asking::Asked`], the dispatch parked on them.
pub(crate) fn drive_turn_asking(kernel: &crate::kernel::RuntimeKernel, message: &crate::kernel::Turn<'_>, progress: Progress<DispatchOutcomes>) -> Asking {
    turn_loop(kernel, message, progress)
}

fn turn_loop(
    kernel: &crate::kernel::RuntimeKernel,
    message: &crate::kernel::Turn<'_>,
    mut progress: Progress<DispatchOutcomes>,
) -> Asking {
    loop {
        match progress {
            Progress::Done(outcomes) => return Asking::Turn(Turn::Ended(Ok(outcomes))),
            Progress::Await { continuation, requests } => {
                if requests.is_empty()
                    && (continuation.parked_on_call().is_some() || continuation.parked_on_owner_call().is_some() || crate::kernel::RuntimeKernel::parked_on_children(&continuation))
                    && crate::kernel::scheduler::turn_parks()
                {
                    return Asking::Turn(Turn::Parked(continuation));
                }
                if requests.is_empty() && crate::kernel::scheduler::turn_yielded() {
                    return Asking::Turn(Turn::Yielded(continuation));
                }
                // Nothing here can wake it: resuming at once would spin.
                if requests.is_empty() && !crate::kernel::RuntimeKernel::parked_reply_ready(&continuation) {
                    return Asking::Turn(Turn::Ended(Err(DispatchError::Kernel(crate::kernel::scheduler::serve::self_wait("a turn that cannot park, parked on a reply")))));
                }
                if !requests.is_empty() {
                    return Asking::Asked(continuation, requests);
                }
                progress = match kernel.resume_as(message, continuation, Vec::new()) {
                    Ok(progress) => progress,
                    Err(error) => return Asking::Turn(Turn::Ended(Err(error))),
                };
            }
        }
    }
}

/// Check `replies` against `pending` and turn them into the exchanges the replayed step is served from.
pub(crate) fn accept_replies(
    pending: &[PendingRequest],
    replies: Vec<IoReply>,
    check: &dyn Fn(&IoRequest, IoAnswer) -> IoAnswer,
) -> Result<Vec<Exchange>, ResumeError> {
    let mut answers: Vec<Option<IoAnswer>> = vec![None; pending.len()];
    for reply in replies {
        let Some(at) = pending.iter().position(|p| p.id == reply.id) else {
            return Err(ResumeError::Unknown(reply.id));
        };
        if answers[at].is_some() {
            return Err(ResumeError::Duplicate(reply.id));
        }
        let given = match reply.answer {
            IoAnswer::Unprovided => super::hosts::unprovided_answer(&pending[at].request),
            other => other,
        };
        if !given.answers(&pending[at].request) {
            tracing::warn!(request = ?pending[at].request, answer = ?given, thread = ?std::thread::current().id(), "an answer is not the kind its request calls for");
            return Err(ResumeError::WrongKind(reply.id));
        }
        answers[at] = Some(check(&pending[at].request, given));
    }
    pending
        .iter()
        .zip(answers)
        .map(|(p, answer)| match answer {
            Some(answer) => Ok(Exchange::new(p.request.clone(), answer)),
            None => Err(ResumeError::Unanswered(p.id)),
        })
        .collect()
}


/// A compare-and-commit over `source` (EXEC-STORE-5): every row must still equal the version the kernel read, then the
/// puts and deletes apply as one atomic batch.
pub(super) fn commit_on(source: &dyn EntitySource, rows: &[RowCommit]) -> Result<bool, String> {
    for row in rows {
        let current = source.find(&row.entity_type, &row.id)?.map(|r| (*r).clone());
        if current != row.expected {
            return Ok(false);
        }
    }
    let ops: Vec<RowWriteOp> = rows
        .iter()
        .filter_map(|row| match &row.write {
            RowCommitWrite::Keep => None,
            RowCommitWrite::Put { row: data } => Some(RowWriteOp::Upsert { entity_type: row.entity_type.clone(), data: data.clone() }),
            RowCommitWrite::Delete => Some(RowWriteOp::Delete { entity_type: row.entity_type.clone(), id: row.id.clone(), guard: None }),
        })
        .collect();
    if ops.is_empty() {
        return Ok(true);
    }
    match source.write_batch(&RowWriteBatch { ops, on_failure: RowWriteFailureMode::Atomic }) {
        Some(Ok(outcomes)) if outcomes.iter().all(RowWriteOutcome::applied) => Ok(true),
        Some(Ok(outcomes)) => Err(format!("the commit did not apply: {outcomes:?}")),
        Some(Err(error)) => Err(error),
        None => Err("this source cannot commit rows atomically".to_string()),
    }
}

#[cfg(test)]
mod answer_now_tests {
    use super::*;
    use orbital_core_base::json_value::from_json_value;
    use std::cell::Cell;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn port() -> IoPort {
        IoPort::new(Arc::new(HostAnswered), None, None)
    }

    fn row(id: &str) -> Value {
        from_json_value(&(serde_json::json!({ "id": id }))).unwrap()
    }

    fn read(id: &str) -> IoRequest {
        IoRequest::ReadRow { entity_type: "T".to_string(), id: id.to_string(), collection: "T".to_string() }
    }

    fn answered_row(request: &IoRequest) -> IoAnswer {
        match request {
            IoRequest::ReadRow { id, .. } => IoAnswer::Row(Ok(row(id))),
            other => panic!("unexpected ask {other:?}"),
        }
    }

    #[test]
    fn an_ask_the_driver_answers_at_once_evaluates_the_step_once() {
        let port = port();
        let asked = Arc::new(AtomicUsize::new(0));
        let evaluated = Cell::new(0);
        let counter = Arc::clone(&asked);
        let answer: Arc<NowFn> = Arc::new(move |request: &IoRequest| {
            counter.fetch_add(1, Ordering::SeqCst);
            Some(answered_row(request))
        });
        let (found, end) = {
            let _now = port.answer_now(answer);
            port.run_step_as(Vec::new(), Default::default(), Default::default(), |port| {
                evaluated.set(evaluated.get() + 1);
                (port.find("T", "1"), port.find("T", "2"))
            })
        };
        assert!(matches!(&found, (Ok(Some(_)), Ok(Some(_)))), "{found:?}");
        assert_eq!((evaluated.get(), asked.load(Ordering::SeqCst)), (1, 2));
        assert!(end.pending.is_empty() && end.diverged.is_none());
        assert_eq!(end.journal.len(), 2, "each answered ask is journaled for a replay");
    }

    #[test]
    fn control_an_ask_answered_later_parks_the_step_and_replays_it_once_per_answer() {
        let port = port();
        let evaluated = Cell::new(0);
        let mut journal = Vec::new();
        let found = loop {
            evaluated.set(evaluated.get() + 1);
            let (found, end) = port.run_step_as(journal, Default::default(), Default::default(), |port| (port.find("T", "1"), port.find("T", "2")));
            if end.pending.is_empty() {
                break found;
            }
            assert_eq!(end.pending.len(), 1, "an unkeyed ask is the step's one pending request");
            journal = end.journal;
            journal.push(Exchange::new(end.pending[0].clone(), answered_row(&end.pending[0])));
        };
        assert!(matches!(&found, (Ok(Some(_)), Ok(Some(_)))), "{found:?}");
        assert_eq!(evaluated.get(), 3);
    }

    /// A group of two fetches (EXEC-QUEUE-8a): the first reads row 1 and, once it has it, row 1b; the second reads row 2.
    fn group_step(port: &IoPort) -> (Result<Option<Arc<Value>>, String>, Result<Option<Arc<Value>>, String>) {
        port.set_fetch_group(Some((1, 0)));
        let first = port.find("T", "1").and_then(|found| match found {
            Some(_) => port.find("T", "1b"),
            None => Ok(None),
        });
        let second = port.find("T", "2");
        port.set_fetch_group(None);
        (first, second)
    }

    fn answer_round(journal: &mut Vec<Exchange>, pending: &[IoRequest]) {
        let ahead = pending.len() > 1;
        journal.extend(pending.iter().map(|request| Exchange { ahead, ..Exchange::new(request.clone(), answered_row(request)) }));
    }

    #[test]
    fn exec_queue_8a_a_group_fetch_asking_again_in_a_later_round_replays_without_diverging() {
        let port = port();
        let mut journal = Vec::new();
        let mut rounds = Vec::new();
        let found = loop {
            let (found, end) = port.run_step_as(journal, Default::default(), Default::default(), group_step);
            assert!(end.diverged.is_none(), "{:?}", end.diverged);
            if end.pending.is_empty() {
                break found;
            }
            rounds.push(end.pending.clone());
            journal = end.journal;
            answer_round(&mut journal, &end.pending);
        };
        assert_eq!(rounds, vec![vec![read("1"), read("2")], vec![read("1b")]]);
        assert!(matches!(&found, (Ok(Some(_)), Ok(Some(_)))), "{found:?}");
    }

    #[test]
    fn control_exec_queue_8a_an_answer_taken_ahead_that_the_replay_never_asks_is_a_divergence() {
        let port = port();
        let mut journal = Vec::new();
        answer_round(&mut journal, &[read("1"), read("2")]);
        let (_, end) = port.run_step_as(journal, Default::default(), Default::default(), |port| port.find("T", "1"));
        assert!(matches!(&end.diverged, Some(ResumeError::Unclaimed(request)) if **request == read("2")), "{:?}", end.diverged);
    }

    #[test]
    fn an_ask_the_driver_cannot_answer_at_once_parks_the_step_after_the_ones_it_answered() {
        let port = port();
        let answer: Arc<NowFn> = Arc::new(|request: &IoRequest| (*request == read("1")).then(|| answered_row(request)));
        let (_, end) = {
            let _now = port.answer_now(answer);
            port.run_step_as(Vec::new(), Default::default(), Default::default(), |port| (port.find("T", "1"), port.find("T", "2")))
        };
        assert_eq!(end.pending.as_slice(), &[read("2")]);
        assert_eq!(end.journal.len(), 1);
        let (found, replayed) = port.run_step_as(end.journal, Default::default(), Default::default(), |port| (port.find("T", "1"), port.find("T", "2")));
        assert_eq!(replayed.pending.as_slice(), &[read("2")], "the answered ask replays from the journal, not the answerer");
        assert!(found.1.is_err());
    }

    #[test]
    fn an_answer_of_the_wrong_kind_is_not_taken_and_the_ask_parks() {
        let port = port();
        let answer: Arc<NowFn> = Arc::new(|_: &IoRequest| Some(IoAnswer::Clock(Ok(0))));
        let (_, end) = {
            let _now = port.answer_now(answer);
            port.run_step_as(Vec::new(), Default::default(), Default::default(), |port| port.find("T", "1"))
        };
        assert_eq!(end.pending.as_slice(), &[read("1")]);
        assert!(end.journal.is_empty());
    }

    #[test]
    fn an_answerer_is_gone_when_its_guard_drops() {
        let port = port();
        let answer: Arc<NowFn> = Arc::new(|request: &IoRequest| Some(answered_row(request)));
        drop(port.answer_now(answer));
        let (_, end) = port.run_step_as(Vec::new(), Default::default(), Default::default(), |port| port.find("T", "1"));
        assert_eq!(end.pending.as_slice(), &[read("1")]);
    }

    #[test]
    fn an_ask_that_can_start_a_dispatch_is_never_given_to_the_answerer_and_parks_without_deadlock() {
        let port = Arc::new(port());
        let asked = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&asked);
        let answer: Arc<NowFn> = Arc::new(move |_: &IoRequest| {
            counter.fetch_add(1, Ordering::SeqCst);
            Some(IoAnswer::CredentialModeRead(Err("never asked".to_string())))
        });
        let (done, wait) = std::sync::mpsc::channel();
        let stepping = Arc::clone(&port);
        std::thread::spawn(move || {
            let _now = stepping.answer_now(answer);
            let (_, end) = stepping.run_step_as(Vec::new(), Default::default(), Default::default(), |step| step.ask(|| IoRequest::CredentialModeRead));
            let _ = done.send(end.pending.len());
        });
        assert_eq!(wait.recv_timeout(std::time::Duration::from_secs(10)).expect("the step finished"), 1);
        assert_eq!(asked.load(Ordering::SeqCst), 0);
    }

    fn configured_clock() -> crate::config::DispatchClock {
        Arc::new(|| 1_234_567.0)
    }

    #[test]
    fn a_clock_ask_is_answered_from_the_kernels_clock_by_both_answerers() {
        let clock = configured_clock();
        let kernel_side = port().with_clock(Some(clock.clone())).answer_here(&IoRequest::Clock);
        let host_side = BlockingHost { source: &HostAnswered, service: None, substrate: None }.answer_at(Some(&clock), &IoRequest::Clock);
        assert!(matches!(kernel_side, IoAnswer::Clock(Ok(1_234_567))), "{kernel_side:?}");
        assert!(matches!(host_side, IoAnswer::Clock(Ok(1_234_567))), "{host_side:?}");
    }

    #[test]
    fn a_hostless_guests_clock_ask_reads_its_configured_clock() {
        let checks = crate::resumable::KernelRowChecks { program: Default::default(), contained: true };
        let answered = port().with_clock(Some(configured_clock())).answer_hostless(&IoRequest::Clock, &checks);
        assert!(matches!(answered, IoAnswer::Clock(Ok(1_234_567))), "{answered:?}");
    }

    struct OneName;

    impl crate::resumable::DirectOs for OneName {
        fn ask(&self, request: IoRequest, _: Option<crate::resumable::CallSite>) -> Option<IoAnswer> {
            matches!(request, IoRequest::Os { .. }).then(|| IoAnswer::Os(Ok(orbital_core_base::value::Value::string("held".to_string()).into())))
        }
    }

    #[test]
    fn a_hostless_guests_os_ask_is_answered_by_its_direct_os() {
        let checks = crate::resumable::KernelRowChecks { program: Default::default(), contained: true };
        let ask = IoRequest::Os { op: orbital_core_base::os::OsOp::Getenv, args: Vec::new(), key: None, site: None, principal: None, orbital: None };
        let port = port();
        port.set_direct_os(Some(Arc::new(OneName)));
        let answered = port.answer_hostless(&ask, &checks);
        assert!(matches!(answered, IoAnswer::Os(Ok(_))), "{answered:?}");
    }

    #[test]
    fn control_a_hostless_guest_with_no_direct_os_answers_an_os_ask_unsupported() {
        let checks = crate::resumable::KernelRowChecks { program: Default::default(), contained: true };
        let ask = IoRequest::Os { op: orbital_core_base::os::OsOp::Getenv, args: Vec::new(), key: None, site: None, principal: None, orbital: None };
        let answered = port().answer_hostless(&ask, &checks);
        assert!(matches!(answered, IoAnswer::Os(Err(_))), "{answered:?}");
    }

    #[test]
    fn control_a_hostless_guests_ask_that_is_no_row_or_clock_ask_is_unprovided() {
        let checks = crate::resumable::KernelRowChecks { program: Default::default(), contained: true };
        let ask = IoRequest::Substrate { op: "audio/clock".to_string(), args: Vec::new(), key: None, site: None, asker: Default::default() };
        let answered = port().with_clock(Some(configured_clock())).answer_hostless(&ask, &checks);
        assert!(matches!(answered, IoAnswer::Substrate(Err(_))), "{answered:?}");
    }

    #[test]
    fn a_random_ask_is_answered_by_the_kernel_as_a_blocking_host_answers_it() {
        let ask = IoRequest::Random { bytes: 16 };
        let kernel_side = port().answer_here(&ask);
        let host_side = BlockingHost { source: &HostAnswered, service: None, substrate: None }.answer(&ask);
        assert!(matches!(&kernel_side, IoAnswer::Random(Ok(bytes)) if bytes.expose().len() == 16), "{kernel_side:?}");
        assert!(matches!(&host_side, IoAnswer::Random(Ok(bytes)) if bytes.expose().len() == 16), "{host_side:?}");
    }

    #[test]
    fn a_missing_service_handler_is_refused_with_one_message_by_both_answerers() {
        let call = IoRequest::CallService {
            service: "registry".to_string(),
            method: "publish".to_string(),
            args: Value::Null,
            key: None,
            caller: None,
            record: None,
            site: None,
        };
        let kernel_side = port().answer_here(&call);
        let host_side = BlockingHost { source: &HostAnswered, service: None, substrate: None }.answer(&call);
        let expected = "Integration not configured: registry.publish".to_string();
        assert!(matches!(&kernel_side, IoAnswer::Service(Err(message)) if *message == expected), "{kernel_side:?}");
        assert!(matches!(&host_side, IoAnswer::Service(Err(message)) if *message == expected), "{host_side:?}");
    }

    #[test]
    fn cancelling_a_call_with_no_service_handler_is_a_no_op_on_both_answerers() {
        let cancel = IoRequest::CancelCall { key: "k".to_string() };
        let kernel_side = port().answer_here(&cancel);
        let host_side = BlockingHost { source: &HostAnswered, service: None, substrate: None }.answer(&cancel);
        assert!(matches!(kernel_side, IoAnswer::Cancelled(Ok(()))), "{kernel_side:?}");
        assert!(matches!(host_side, IoAnswer::Cancelled(Ok(()))), "{host_side:?}");
    }

    #[test]
    fn a_substrate_ask_with_no_host_is_refused_with_one_failure_by_both_answerers() {
        let ask = IoRequest::Substrate { op: "program/read".to_string(), args: Vec::new(), key: None, site: None, asker: Default::default() };
        let kernel_side = port().answer_here(&ask);
        let host_side = BlockingHost { source: &HostAnswered, service: None, substrate: None }.answer(&ask);
        let expected = super::super::hosts::unprovided(&ask).substrate_failure();
        assert!(matches!(&kernel_side, IoAnswer::Substrate(Err(failure)) if failure.message == expected.message && failure.errors == expected.errors), "{kernel_side:?}");
        assert!(matches!(&host_side, IoAnswer::Substrate(Err(failure)) if failure.message == expected.message && failure.errors == expected.errors), "{host_side:?}");
    }

    fn typed_kernel() -> Arc<crate::kernel::RuntimeKernel> {
        let schema: orbital_core_base::schema::types::OrbitalSchema = from_json_value(&(serde_json::json!({
            "name": "Shapes",
            "typeContractVersion": 1, "orbitals": [{
                "name": "Main",
                "entity": { "name": "T", "persistence": "persistent", "collection": "ts",
                    "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number" }] },
                "traits": []
            }]
        })))
        .unwrap();
        let kernel = crate::kernel::RuntimeKernel::new(
            orbital_core_base::effect_types::RuntimeEnvironment::Server,
            Arc::new(crate::entity_source::InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
            crate::support::config(),
        );
        kernel.register_schema(schema).unwrap();
        kernel
    }

    fn found_through_answer_now(kernel: &crate::kernel::RuntimeKernel, row: Value) -> Result<Option<Arc<Value>>, String> {
        let answer: Arc<NowFn> = Arc::new(move |_: &IoRequest| Some(IoAnswer::Row(Ok(row.clone()))));
        let turn = kernel.program_turn();
        let _now = turn.answer_now(answer);
        turn.step_find("T", "1")
    }

    #[test]
    fn an_answer_given_at_the_ask_point_is_refused_when_its_row_misfits_exactly_as_a_resumed_reply_is() {
        let kernel = typed_kernel();
        let misfit = from_json_value::<Value>(&(serde_json::json!({ "id": "1", "n": "not a number" }))).unwrap();
        let resumed = match kernel.checked_answer(&read("1"), IoAnswer::Row(Ok(misfit.clone()))) {
            IoAnswer::Row(Err(message)) => message,
            other => panic!("a misfit row was not refused: {other:?}"),
        };
        assert_eq!(found_through_answer_now(&kernel, misfit), Err(resumed));
    }

    /// `request` driven by [`drive_blocking`] inside a turn: how often the answerer was reached, and how the drive ended.
    fn driven_in_a_turn(request: IoRequest) -> (usize, String) {
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let kernel = typed_kernel();
            let driven = Arc::clone(&kernel);
            let ran: Result<(usize, String), crate::kernel::KernelError> = {
                let _turn = crate::kernel::scheduler::TurnMark::enter();
                let reached = AtomicUsize::new(0);
                let progress = Progress::Await {
                    continuation: driven.program_turn().idle_continuation(),
                    requests: vec![PendingRequest { id: RequestId::from_raw(1), request }],
                };
                let ended = drive_blocking(&driven, progress, &|_| {
                    reached.fetch_add(1, Ordering::SeqCst);
                    IoAnswer::Clock(Ok(0))
                });
                Ok((reached.load(Ordering::SeqCst), format!("{:?}", ended.map(|_| ()).map_err(|error| error.to_string()))))
            };
            let _ = done.send(ran.expect("the entry ran"));
        });
        result.recv_timeout(std::time::Duration::from_secs(5)).expect("the drive ended")
    }

    #[test]
    fn an_os_wait_driven_inside_a_turn_is_refused_before_it_is_answered_in_place() {
        let wait = IoRequest::Os { op: orbital_core_base::os::OsOp::Wait, args: Vec::new(), key: None, site: None, principal: None, orbital: None };
        let (reached, ended) = driven_in_a_turn(wait);
        assert_eq!(reached, 0);
        assert!(ended.contains("wait on itself"), "{ended}");
    }

    #[test]
    fn later_guest_work_driven_inside_a_turn_is_refused_before_it_starts() {
        let starts = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&starts);
        let work = crate::resumable::GuestWorkOnce::later(Box::new(move |done| {
            counter.fetch_add(1, Ordering::SeqCst);
            done(Ok(Value::Null));
        }));
        let (_, ended) = driven_in_a_turn(IoRequest::GuestWork { op: "kernel/submit", work, key: None, site: None, reply: None });
        assert_eq!(starts.load(Ordering::SeqCst), 0);
        assert!(ended.contains("wait on itself"), "{ended}");
    }

    #[test]
    fn a_row_ask_driven_inside_a_turn_is_refused_before_it_is_answered_in_place() {
        let (reached, ended) = driven_in_a_turn(read("1"));
        assert_eq!(reached, 0);
        assert!(ended.contains("wait on itself"), "{ended}");
    }

    #[test]
    fn control_a_clock_ask_driven_inside_a_turn_is_answered() {
        assert_eq!(driven_in_a_turn(IoRequest::Clock).0, 1);
    }

    fn folded(replies: Vec<IoReply>) -> String {
        let pending: Vec<PendingRequest> = ["a", "b", "c"].iter().zip(1..).map(|(id, n)| PendingRequest { id: RequestId::from_raw(n), request: read(id) }).collect();
        format!("{:?}", accept_replies(&pending, replies, &|_, answer| answer).unwrap())
    }

    fn replies_in(order: [(u64, &str); 3]) -> Vec<IoReply> {
        order.into_iter().map(|(n, id)| IoReply { id: RequestId::from_raw(n), answer: IoAnswer::Row(Ok(row(id))) }).collect()
    }

    #[test]
    fn answers_fold_in_ask_order_whatever_order_they_land() {
        let in_order = folded(replies_in([(1, "a"), (2, "b"), (3, "c")]));
        assert_eq!(folded(replies_in([(3, "c"), (1, "a"), (2, "b")])), in_order);
    }

    #[test]
    fn control_an_answer_folds_under_the_ask_it_names() {
        let in_order = folded(replies_in([(1, "a"), (2, "b"), (3, "c")]));
        assert_ne!(folded(replies_in([(1, "b"), (2, "a"), (3, "c")])), in_order);
    }

    #[test]
    fn control_a_fitting_row_given_at_the_ask_point_passes() {
        let kernel = typed_kernel();
        let fitting = from_json_value::<Value>(&(serde_json::json!({ "id": "1", "n": 3 }))).unwrap();
        assert!(matches!(found_through_answer_now(&kernel, fitting), Ok(Some(_))));
    }

    fn limited_list_and_batch_write(answerer: bool) -> (Vec<&'static str>, usize, usize) {
        let cache = Arc::new(crate::entity_source::InMemoryEntityCache::new());
        cache.create("T", &row("held")).unwrap();
        let port = IoPort::new(cache.clone() as Arc<dyn EntitySource>, None, None);
        port.set_rows_in_kernel(true);
        let asked = Arc::new(orbital_core_base::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&asked);
        let answer: Arc<NowFn> = Arc::new(move |request: &IoRequest| match request {
            IoRequest::ListRows { .. } => {
                seen.lock().push("list");
                Some(IoAnswer::Rows(Ok(Vec::new())))
            }
            IoRequest::WriteRows { .. } => {
                seen.lock().push("write");
                Some(IoAnswer::Wrote(Ok(Vec::new())))
            }
            other => panic!("unexpected ask {other:?}"),
        });
        let _now = answerer.then(|| port.answer_now(answer));
        let listed = port.list_limited("T", 5).unwrap().len();
        let create = RowWriteOp::Create { entity_type: "T".to_string(), data: row("new") };
        let batch = RowWriteBatch { ops: vec![create], on_failure: RowWriteFailureMode::Stop };
        port.write_batch(&batch).unwrap().unwrap();
        let asked = asked.lock().clone();
        (asked, listed, cache.list("T").unwrap().len())
    }

    #[test]
    fn a_step_less_limited_list_and_batch_write_reach_the_installed_answerer() {
        assert_eq!(limited_list_and_batch_write(true), (vec!["list", "write"], 0, 1));
    }

    #[test]
    fn control_with_no_answerer_a_step_less_limited_list_and_batch_write_reach_the_source() {
        assert_eq!(limited_list_and_batch_write(false), (Vec::new(), 1, 2));
    }

    fn found_in_a_source_holding_the_row(answerer: bool) -> Result<Option<Arc<Value>>, String> {
        let cache = Arc::new(crate::entity_source::InMemoryEntityCache::new());
        cache.create("T", &row("1")).unwrap();
        let port = IoPort::new(cache as Arc<dyn EntitySource>, None, None);
        let declines: Arc<NowFn> = Arc::new(|_: &IoRequest| None);
        let _now = answerer.then(|| port.answer_now(declines));
        port.find("T", "1")
    }

    #[test]
    fn a_step_less_ask_the_host_answerer_declines_is_unprovided_and_never_read_from_the_source() {
        let IoAnswer::Row(Err(unprovided)) = super::super::hosts::unprovided_answer(&read("1")) else {
            panic!("a row read is unprovided as a failed row");
        };
        assert_eq!(found_in_a_source_holding_the_row(true), Err(unprovided));
    }

    #[test]
    fn control_with_no_answerer_a_step_less_read_is_answered_by_the_source() {
        assert!(matches!(found_in_a_source_holding_the_row(false), Ok(Some(_))));
    }

    #[test]
    fn control_a_kernel_held_runtime_row_is_read_from_memory_past_a_declining_answerer() {
        let port = port();
        port.serve_runtime_rows(true);
        port.claim_runtime("T");
        port.create("T", &row("1")).unwrap();
        let declines: Arc<NowFn> = Arc::new(|_: &IoRequest| None);
        let _now = port.answer_now(declines);
        assert!(matches!(port.find("T", "1"), Ok(Some(_))));
    }
}
