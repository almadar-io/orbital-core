//! The commands of `proc/submit` on the processes of one kernel's owner pool (EXEC-METAL-8, EXEC-CONC-7, EXEC-CONC-11,
//! EXEC-CONC-15). Each acts on the pool's own tables: a process's mailbox is made the way a first message makes it, its
//! record leaves by the one drop of the record table, a hold is the hold a parked turn takes, and a post is refused at the
//! bound a delivery is refused at.

use super::*;
use orbital_core_base::operator_options::{ProcSubmitCreate, ProcSubmitDrop, ProcSubmitHold, ProcSubmitMonitor, ProcSubmitPost, ProcSubmitRelease, ProcSubmitTake};
use orbital_core_base::os_grants::ProcKind;

/// Why a command did not run: the kind the answer names (`mailbox-full`, `not-found`, `exists`, `invalid`, `denied`) and why.
#[derive(Debug, Clone)]
pub(crate) struct ProcFailure {
    pub(crate) kind: &'static str,
    pub(crate) message: String,
}

impl ProcFailure {
    pub(crate) fn new(kind: &'static str, message: impl Into<String>) -> Self {
        ProcFailure { kind, message: message.into() }
    }

    /// The failure as the answer of the command that met it.
    pub(crate) fn value(&self) -> Value {
        Value::record([("kind", Value::string(self.kind)), ("message", Value::string(self.message.as_str()))])
    }
}

/// Who hears of a process's end, and the address it named the process by, which is the one it is told.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::kernel) struct Monitor {
    by: ProcessId,
    named: ProcessId,
}

/// Whether anything but the submit holds keeps `proc` (the turn in hand is the caller's to judge).
fn has_work(proc: &Proc) -> bool {
    !proc.queue.is_empty() || proc.asking > 0 || proc.starting > 0 || !proc.instances.is_empty() || proc.held > proc.holds_made || proc.host_parks.iter().any(|park| !park.ended) || proc.traits_at_work()
}

fn in_flight(id: &ProcessId) -> ProcFailure {
    ProcFailure::new("invalid", format!("process {} has work in flight: its queue, a parked turn or an ask", id.spelled()))
}

/// Give back `proc`'s submit holds and unmake it; answers who monitored it, and the mailboxes its last hold kept waiting.
fn release_for_drop(id: &ProcessId, proc: &mut Proc) -> Result<(Vec<Monitor>, Vec<ProcessId>), ProcFailure> {
    if has_work(proc) {
        return Err(in_flight(id));
    }
    let mut released = Vec::new();
    while proc.holds_made > 0 {
        released.append(&mut proc.hold_down());
        proc.holds_made -= 1;
    }
    proc.created = false;
    Ok((std::mem::take(&mut proc.monitors), released))
}

/// One command of a `proc/submit` list, read and checked.
#[derive(Debug, Clone)]
pub(crate) enum ProcCommand {
    Create { kind: String, key: String },
    /// `poster` is the trait that posts, which the asking step fills in; the delivery record names it.
    /// `op` is the operation of the step that posts, filled in with `poster`: the receiver's work is part of it.
    Post { id: ProcessId, trait_name: Option<String>, event: String, payload: Value, poster: BusEventSource, op: Option<crate::kernel::OpId> },
    Take { id: ProcessId, kind: Option<String>, except: Vec<String> },
    Hold { id: ProcessId },
    Release { id: ProcessId },
    Monitor { id: ProcessId },
}

pub(super) fn process(spelled: &str) -> Result<ProcessId, String> {
    // A store driver's process answers row asks alone: no program names it.
    ProcessId::parse(spelled).filter(|id| !matches!(id, ProcessId::Driver(_))).ok_or_else(|| format!("`{spelled}` names no process; write program, session:<viewer>, <trait>#<row> or store-call:<key>"))
}

impl ProcCommand {
    /// The process the command names; a `create` names the one it makes by its key.
    fn names(&self) -> Option<&ProcessId> {
        match self {
            ProcCommand::Create { .. } => None,
            ProcCommand::Post { id, .. } | ProcCommand::Take { id, .. } | ProcCommand::Hold { id } | ProcCommand::Release { id } | ProcCommand::Monitor { id } => Some(id),
        }
    }

    /// The proc kind the command needs a grant for.
    pub(crate) fn kind(&self) -> ProcKind {
        match self {
            ProcCommand::Create { .. } => ProcKind::Create,
            ProcCommand::Post { .. } => ProcKind::Post,
            ProcCommand::Take { .. } => ProcKind::Take,
            ProcCommand::Hold { .. } => ProcKind::Hold,
            ProcCommand::Release { .. } => ProcKind::Release,
            ProcCommand::Monitor { .. } => ProcKind::Monitor,
        }
    }

    /// The process a `drop` entry names, and the guest it names; `None` for any other entry. A drop is not a command run
    /// here: it is queued as its target's own last message ([`RuntimeKernel::begin_drop`]).
    pub(crate) fn read_drop(command: &Value) -> Option<Result<(ProcessId, Option<String>), String>> {
        let (name, body) = command.as_object().filter(|object| object.len() == 1).and_then(|object| object.get_index(0))?;
        (name.as_str() == "drop").then(|| {
            let read = ProcSubmitDrop::read(Some(body)).map_err(|error| error.to_string())?;
            Ok((process(&read.id)?, read.guest))
        })
    }

    /// The command a list entry names, and the guest it names (`None`: the asking kernel).
    pub(crate) fn read(command: &Value) -> Result<(ProcCommand, Option<String>), String> {
        let (name, body) = command
            .as_object()
            .filter(|object| object.len() == 1)
            .and_then(|object| object.get_index(0))
            .ok_or_else(|| "a command is a record with exactly one key".to_string())?;
        let body = Some(body);
        let refused = |error: orbital_core_base::operator_options::OptionError| error.to_string();
        Ok(match name.as_str() {
            "create" => {
                let read = ProcSubmitCreate::read(body).map_err(refused)?;
                (ProcCommand::Create { kind: read.kind, key: read.key }, read.guest)
            }
            "post" => {
                let read = ProcSubmitPost::read(body).map_err(refused)?;
                let event = match read.message.get("event").and_then(Value::as_str) {
                    Some(event) if !event.is_empty() => event.to_string(),
                    _ => return Err("post: the message's `event` is a non-empty text".to_string()),
                };
                let payload = read.message.get("payload").cloned().unwrap_or(Value::Null);
                if read.message.as_object().is_some_and(|fields| fields.keys().any(|key| key.as_str() != "event" && key.as_str() != "payload")) {
                    return Err("post: a message has `event` and `payload` only".to_string());
                }
                (ProcCommand::Post { id: process(&read.id)?, trait_name: read.r#trait, event, payload, poster: BusEventSource::default(), op: None }, read.guest)
            }
            "take" => {
                let read = ProcSubmitTake::read(body).map_err(refused)?;
                (ProcCommand::Take { id: process(&read.id)?, kind: read.kind, except: read.except.unwrap_or_default() }, read.guest)
            }
            "hold" => {
                let read = ProcSubmitHold::read(body).map_err(refused)?;
                (ProcCommand::Hold { id: process(&read.id)? }, read.guest)
            }
            "release" => {
                let read = ProcSubmitRelease::read(body).map_err(refused)?;
                (ProcCommand::Release { id: process(&read.id)? }, read.guest)
            }
            "monitor" => {
                let read = ProcSubmitMonitor::read(body).map_err(refused)?;
                (ProcCommand::Monitor { id: process(&read.id)? }, read.guest)
            }
            other => return Err(format!("`{other}` is not a command; create, drop, post, take, hold, release and monitor are")),
        })
    }
}

impl RuntimeKernel {
    /// The process `id` ended or crashed: each row that monitored it hears `$PROC_DOWN { id, reason, error? }` through the
    /// mailbox a post uses, through the listens that name it, their `when` and `with` evaluated as for any listened event. A process nobody monitors tells no one.
    pub(crate) fn notify_proc_down(&self, id: &ProcessId, reason: &str, error: Option<&str>) {
        let monitors = self.owners.procs.with(id, |proc| std::mem::take(&mut proc.monitors)).unwrap_or_default();
        self.owners.rest(id);
        self.deliver_proc_down(monitors, reason, error);
    }

    fn deliver_proc_down(&self, monitors: Vec<Monitor>, reason: &str, error: Option<&str>) {
        for Monitor { by: monitor, named } in monitors {
            let mut fields = vec![("id", Value::string(named.spelled().as_str())), ("reason", Value::string(reason))];
            if let Some(error) = error {
                fields.push(("error", Value::string(error)));
            }
            let payload = Value::object(fields.into_iter().map(|(key, value)| (key.into(), value)).collect::<ValueMap>());
            let mut heard = Vec::new();
            self.program_turn().collect_listener_targets(&BusEventSource::default(), "", orbital_core_base::bus_event::PROC_DOWN_EVENT, &payload, &[], &mut heard);
            let op = if heard.is_empty() { None } else { self.root_op() };
            for item in &heard {
                let trait_name = item.trait_name.as_str();
                let (at, context, to) = match &monitor {
                    // Of a row several traits step, only one that is on it hears.
                    ProcessId::Row(owner, row)
                        if self.row_owner(trait_name) == *owner
                            && (self.records.holds_state(monitor.borrowed(), trait_name, row) || !self.records.held_by_another_trait(monitor.borrowed(), trait_name, row)) =>
                    {
                        (Some(Box::new((item.trait_name.clone(), row.to_string()))), Arc::new(crate::kernel::viewer_dispatch::RunContext::detached().with_op(op)), monitor.clone())
                    }
                    ProcessId::Program if self.program_wide(trait_name) => (None, Arc::new(crate::kernel::viewer_dispatch::RunContext::detached().with_op(op)), monitor.clone()),
                    ProcessId::Session(session) | ProcessId::Part(session, _) if !self.program_wide(trait_name) => {
                        let context = crate::kernel::viewer_dispatch::RunContext::detached().with_op(op).resumed_as(Some(Arc::clone(session)), None, false, false, true);
                        (None, Arc::new(context), monitor.clone())
                    }
                    _ => continue,
                };
                let mut item = item.clone();
                if let Some(at) = &at {
                    item.row = Some(at.1.clone());
                    item.listen_key = None;
                }
                let sent = SentUnit { item, at, steps: 0, memory: Default::default(), context, ticket: None, posted: true };
                self.owners.mail(to, OwnerMessage::Deliver(Box::new(sent)));
            }
        }
    }

    /// The id of the identity row `@user.id` reads in `session`: the subject it is signed in as; `None` for a session with no signed-in member.
    fn session_subject(&self, session: &str) -> Option<Arc<str>> {
        let key = orbital_core_base::session_key::SessionKey::viewer(session).ok()?;
        self.records.identity(&key)?.subject().cloned()
    }

    /// A session ends (EXEC-DIST-20): each program-wide trait, and each route page's shared-row trait, that listens for `$SESSION_FREED` is sent `{ clientId, userId? }` through
    /// the program's mailbox, in declared order, before the session's drop begins. A trait with one instance per session hears nothing: its instance goes with the session.
    pub(crate) fn notify_session_freed(&self, session: &str) {
        let mut fields = vec![("clientId".into(), Value::string(session))];
        if let Some(subject) = self.session_subject(session) {
            fields.push(("userId".into(), Value::string(subject.as_ref())));
        }
        let payload = Value::object(fields.into_iter().collect::<ValueMap>());
        let mut heard = Vec::new();
        self.program_turn().collect_listener_targets(&BusEventSource::default(), "", orbital_core_base::bus_event::SESSION_FREED_EVENT, &payload, &[], &mut heard);
        let op = if heard.is_empty() { None } else { self.root_op() };
        for item in heard {
            if !self.program_wide(item.trait_name.as_str()) && !self.a_shown_row_trait(item.trait_name.as_str()) {
                continue;
            }
            let context = Arc::new(crate::kernel::viewer_dispatch::RunContext::detached().with_op(op));
            let sent = SentUnit { item, at: None, steps: 0, memory: Default::default(), context, ticket: None, posted: true };
            self.owners.mail(ProcessId::Program, OwnerMessage::Deliver(Box::new(sent)));
        }
    }

    /// Whether this kernel holds the process `id` names: its program, a mailbox in the pool or a record.
    fn proc_exists(&self, id: &ProcessId) -> bool {
        if let ProcessId::Part(session, owner) = id {
            let program = self.program();
            let declared = program.trait_definitions.keys().any(|name| self.owner_class(name) == super::OwnerClass::Session && self.row_owner(name) == *owner);
            return declared && self.proc_exists(&ProcessId::Session(Arc::clone(session)));
        }
        matches!(id, ProcessId::Program) || self.owners.procs.with(id, |_| ()).is_some() || self.records.holds(id.borrowed())
    }

    pub(super) fn proc_missing(&self, id: &ProcessId) -> Result<(), ProcFailure> {
        if self.proc_exists(id) {
            Ok(())
        } else {
            Err(ProcFailure::new("not-found", format!("no process {}", id.spelled())))
        }
    }

    /// The process a program's address `<trait>#<row>` reaches: the row's one owner, whichever of its traits it names.
    pub(super) fn addressed(&self, id: &ProcessId) -> ProcessId {
        match id {
            ProcessId::Row(name, row) => ProcessId::Row(self.row_owner(name), Arc::clone(row)),
            own => own.clone(),
        }
    }

    fn may_drop(&self, id: &ProcessId) -> Result<(), ProcFailure> {
        if matches!(id, ProcessId::Program) {
            return Err(ProcFailure::new("invalid", "the program's process lives as long as the program"));
        }
        if let ProcessId::Part(session, _) = id {
            return Err(ProcFailure::new("invalid", format!("{} lives as long as its session: drop session:{session}", id.spelled())));
        }
        self.proc_missing(id)
    }

    /// Refuses at once what a drop refuses; else queues it as the process's last message. `done` hears either, once.
    pub(crate) fn begin_drop(&self, id: &ProcessId, done: Box<dyn FnOnce(Result<(), ProcFailure>) + Send>) {
        let id = &self.addressed(id);
        if let Err(refused) = self.may_drop(id) {
            return done(Err(refused));
        }
        let pool = self.owner_pool();
        let queued = pool.procs.with_or_new(id, |proc| {
            if proc.queued || has_work(proc) {
                return Err(done);
            }
            Ok(pool.put_in(proc, OwnerMessage::Drop { id: id.clone(), done }, Deposit::PastBound, None))
        });
        match queued {
            Err(done) => done(Err(in_flight(id))),
            Ok(start) => {
                if start {
                    pool.start(id.clone());
                }
            }
        }
    }

    /// The drop, run as `id`'s own message: refused when mail or work reached the process behind it. `done` hears either,
    /// once: a session's only after its end has finished.
    pub(super) fn drop_now(self: &Arc<Self>, id: &ProcessId, done: Box<dyn FnOnce(Result<(), ProcFailure>) + Send>) {
        let at_rest = || if self.owners.procs.traits_at_work(id) { Err(in_flight(id)) } else { Ok((Vec::new(), Vec::new())) };
        match self.owners.procs.with(id, |proc| release_for_drop(id, proc)).unwrap_or_else(at_rest) {
            Ok((monitors, released)) => {
                self.owners.wake_each(&released);
                self.dropped(id, monitors, done)
            }
            Err(refused) => done(Err(refused)),
        }
    }

    /// A session is ended as any session's end ends it (EXEC-METAL-8); another process loses its guests and its record.
    fn dropped(self: &Arc<Self>, id: &ProcessId, monitors: Vec<Monitor>, done: Box<dyn FnOnce(Result<(), ProcFailure>) + Send>) {
        match id {
            ProcessId::Session(session) => {
                self.bind_session_ends();
                let kernel = Arc::clone(self);
                self.session_lives.end_here(
                    session,
                    Some(Box::new(move || {
                        kernel.deliver_proc_down(monitors, "ended", None);
                        done(Ok(()));
                    })),
                );
            }
            _ => {
                self.session_lives.close_guests_of(id.borrowed());
                self.records.drop_process(id.borrowed());
                self.deliver_proc_down(monitors, "ended", None);
                done(Ok(()));
            }
        }
    }

    /// Run one `proc/submit` command on this kernel's processes for `asker`. Grants are the caller's to check.
    pub(crate) fn proc_command(&self, command: &ProcCommand, asker: &ProcessId) -> Result<Value, ProcFailure> {
        let pool = &self.owners;
        let id = &command.names().map_or(ProcessId::Program, |id| self.addressed(id));
        match command {
            ProcCommand::Create { kind, key } => {
                let id = match kind.as_str() {
                    "session" => {
                        orbital_core_base::session_key::SessionKey::of(Some(key.as_str())).map_err(|_| ProcFailure::new("invalid", format!("`{key}` is not a session's key")))?;
                        ProcessId::viewer(key)
                    }
                    "row" => match ProcessId::parse(key) {
                        Some(id @ ProcessId::Row(..)) => self.addressed(&id),
                        _ => return Err(ProcFailure::new("invalid", format!("a row's key is <trait>#<row>, not `{key}`"))),
                    },
                    "store-call" if !key.is_empty() => ProcessId::store_call(key),
                    other => return Err(ProcFailure::new("invalid", format!("a `{other}` process with key `{key}` cannot be made"))),
                };
                if self.proc_exists(&id) {
                    return Err(ProcFailure::new("exists", format!("process {} already exists", id.spelled())));
                }
                pool.procs.with_or_new(&id, |proc| proc.created = true);
                Ok(Value::record([("id", Value::string(id.spelled().as_str()))]))
            }
            ProcCommand::Post { id: named, trait_name, event, payload, poster, op } => {
                self.proc_missing(id)?;
                // The receiver steps as itself: the sender is data, never its `@user`. Its work is part of the poster's
                // operation, untraced where the poster's is; a post no step made begins one.
                let op = op.or_else(|| self.root_op());
                let detached = || Arc::new(crate::kernel::viewer_dispatch::RunContext::detached().with_op(op));
                let need_trait = || trait_name.as_deref().ok_or_else(|| ProcFailure::new("invalid", format!("post: {} needs a `trait` to deliver to", id.spelled())));
                let declared = |name: &str| if self.program().trait_definitions.contains_key(name) { Ok(()) } else { Err(ProcFailure::new("invalid", format!("post: `{name}` is no trait of this program"))) };
                let sent = match id {
                    ProcessId::Row(owner, row) => {
                        let addressed = match named {
                            ProcessId::Row(name, _) => name,
                            _ => owner,
                        };
                        let name = trait_name.as_deref().unwrap_or(addressed);
                        if self.row_owner(name) != *owner {
                            return Err(ProcFailure::new("invalid", format!("post: {} is a row of `{owner}`, not of `{}`", id.spelled(), trait_name.as_deref().unwrap_or_default())));
                        }
                        let delivery = crate::effects::response::delivery_record_value(event, payload, poster);
                        SentUnit::posted_to(name, Some(row), event, payload.clone(), delivery, detached())
                    }
                    ProcessId::Program => {
                        let name = need_trait()?;
                        declared(name)?;
                        let delivery = crate::effects::response::delivery_record_value(event, payload, poster);
                        SentUnit::posted_to(name, None, event, payload.clone(), delivery, detached())
                    }
                    ProcessId::Session(session) | ProcessId::Part(session, _) => {
                        let name = need_trait()?;
                        declared(name)?;
                        if let ProcessId::Part(_, owner) = id {
                            if self.row_owner(name) != *owner {
                                return Err(ProcFailure::new("invalid", format!("post: {} is not `{name}`'s process", id.spelled())));
                            }
                        }
                        let delivery = crate::effects::response::delivery_record_value(event, payload, poster);
                        let context = crate::kernel::viewer_dispatch::RunContext::detached().resumed_as(Some(Arc::clone(session)), None, false, false, true).with_op(op);
                        SentUnit::posted_to(name, None, event, payload.clone(), delivery, Arc::new(context))
                    }
                    ProcessId::StoreCall(_) | ProcessId::Driver(_) => {
                        return Err(ProcFailure::new("invalid", format!("post: {} is not a trait's process; only a row, the program or a session takes an event", id.spelled())));
                    }
                };
                if !pool.post(id.clone(), OwnerMessage::Deliver(Box::new(sent))) {
                    return Err(ProcFailure::new("mailbox-full", format!("the mailbox of {} is full ({MAILBOX_BOUND} messages waiting): the message was refused", id.spelled())));
                }
                Ok(Value::object(ValueMap::default()))
            }
            ProcCommand::Take { kind, except, .. } => {
                if let Some(kind) = kind {
                    return Err(ProcFailure::new("invalid", format!("take: a `{kind}` message is the kernel's own work, and taking it would strand its caller; only an event is taken")));
                }
                self.proc_missing(id)?;
                Ok(match pool.take_event(id, except) {
                    None => Value::Null,
                    Some((event, payload)) => Value::record([("event", Value::string(event.as_str())), ("payload", payload)]),
                })
            }
            ProcCommand::Hold { .. } => {
                self.proc_missing(id)?;
                pool.procs.with_or_new(id, |proc| {
                    proc.hold_up();
                    proc.holds_made += 1;
                });
                Ok(Value::object(ValueMap::default()))
            }
            ProcCommand::Release { .. } => {
                self.proc_missing(id)?;
                let released = pool.procs.with(id, |proc| {
                    if proc.holds_made == 0 {
                        return None;
                    }
                    proc.holds_made -= 1;
                    Some(proc.hold_down())
                });
                let Some(Some(released)) = released else {
                    return Err(ProcFailure::new("invalid", format!("process {} has no hold that a proc/submit hold took", id.spelled())));
                };
                pool.rest(id);
                pool.wake_after_turn(id, released);
                Ok(Value::object(ValueMap::default()))
            }
            ProcCommand::Monitor { id: id @ ProcessId::Part(session, _) } => {
                Err(ProcFailure::new("invalid", format!("{} ends with its session: monitor session:{session}", id.spelled())))
            }
            ProcCommand::Monitor { id: named } => {
                self.proc_missing(id)?;
                pool.procs.with_or_new(id, |proc| {
                    let monitor = Monitor { by: asker.clone(), named: named.clone() };
                    if !proc.monitors.contains(&monitor) {
                        proc.monitors.push(monitor);
                    }
                });
                Ok(Value::object(ValueMap::default()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use std::sync::mpsc;
    use std::time::Duration;

    /// A served kernel holding the created process of row `Line#r9`, with a record.
    fn with_row() -> (Arc<RuntimeKernel>, ProcessId) {
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store, crate::support::config());
        kernel.serve_here();
        kernel.proc_command(&ProcCommand::Create { kind: "row".into(), key: "Line#r9".into() }, &ProcessId::Program).expect("the row is made");
        kernel.records.write_states_with(&ProcessId::row("Line", "r9"), |_| {});
        (kernel, ProcessId::row("Line", "r9"))
    }

    /// Sessions `ana` and `bob`, each made as a process and holding the lifetime its mount gave it.
    fn with_sessions() -> Arc<RuntimeKernel> {
        let (kernel, _) = with_row();
        for name in ["ana", "bob"] {
            kernel.proc_command(&ProcCommand::Create { kind: "session".into(), key: name.into() }, &ProcessId::Program).expect("made");
            drop(kernel.program_turn().admit_request(Some(name), true, true).expect("mounted"));
        }
        assert_eq!(kernel.session_lives.life_count(), 2);
        kernel
    }

    fn drop_and_settle(kernel: &Arc<RuntimeKernel>, id: ProcessId) {
        let (done, answered) = mpsc::channel();
        kernel.begin_drop(&id, Box::new(move |answer| done.send(answer.map_err(|refused| refused.message)).expect("the test listens")));
        kernel.settle_host_work();
        assert_eq!(answered.recv_timeout(Duration::from_secs(5)), Ok(Ok(())));
    }

    #[test]
    fn a_dropped_sessions_lifetime_entry_is_gone_without_a_quiet_pass() {
        let kernel = with_sessions();
        drop_and_settle(&kernel, ProcessId::viewer("ana"));
        assert_eq!(kernel.session_lives.life_count(), 1, "the dropped session's lifetime stayed");
        assert!(!kernel.session_lives.end_asked("ana"), "the end stayed asked for");
    }

    #[test]
    fn control_a_dropped_row_leaves_every_session_lifetime() {
        let kernel = with_sessions();
        drop_and_settle(&kernel, ProcessId::row("Line", "r9"));
        assert_eq!(kernel.session_lives.life_count(), 2);
    }

    /// A host whose end callback holds a session's end open until the test releases it.
    struct HoldsTheEnd {
        began: mpsc::Sender<()>,
        release: orbital_core_base::sync::Mutex<mpsc::Receiver<()>>,
    }

    impl crate::kernel::session_life::SessionPending for HoldsTheEnd {
        fn pending(&self, _: &str) -> bool {
            false
        }

        fn session_freed(&self, _: &str) {
            let _ = self.began.send(());
            let _ = self.release.lock().recv_timeout(Duration::from_secs(5));
        }
    }

    /// Session `ana`, mounted, and the held row `Watch#w1` whose trait listens for `$PROC_DOWN`.
    fn with_watched_session() -> Arc<RuntimeKernel> {
        let schema = orbital_core_base::json_value::from_json_value(&serde_json::json!({ "name": "watch", "typeContractVersion": 1, "orbitals": [{
            "name": "Shop",
            "entity": { "name": "Cart", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Watch", "linkedEntity": "Cart",
                "listens": [{ "event": "$PROC_DOWN", "triggers": "DOWN", "key": "@payload.id" }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "DOWN" }] } }],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Watch" }] }] }] }))
        .unwrap();
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store, crate::support::config());
        kernel.register_schema(schema).expect("the program registers");
        for (kind, key) in [("session", "ana"), ("row", "Watch#w1")] {
            kernel.proc_command(&ProcCommand::Create { kind: kind.into(), key: key.into() }, &ProcessId::Program).expect("made");
        }
        kernel.proc_command(&ProcCommand::Hold { id: ProcessId::row("Watch", "w1") }, &ProcessId::Program).expect("held");
        drop(kernel.program_turn().admit_request(Some("ana"), true, true).expect("mounted"));
        kernel
    }

    #[test]
    fn a_dropped_session_is_answered_only_after_its_end_has_run() {
        let kernel = with_watched_session();
        let (began, ending) = mpsc::channel();
        let (release, released) = mpsc::channel();
        kernel.set_session_pending(Arc::new(HoldsTheEnd { began, release: orbital_core_base::sync::Mutex::new(released) }));
        let running = Arc::clone(&kernel);
        std::thread::spawn(move || running.session_lives.end_here("ana", None));
        ending.recv_timeout(Duration::from_secs(5)).expect("the end never ran");
        let (ana, watch) = (ProcessId::viewer("ana"), ProcessId::row("Watch", "w1"));
        kernel.proc_command(&ProcCommand::Monitor { id: ana.clone() }, &watch).expect("monitored");
        let (done, answered) = mpsc::channel();
        kernel.begin_drop(&ana, Box::new(move |answer| done.send(answer.map_err(|refused| refused.message)).expect("the test listens")));
        kernel.settle_host_work();
        assert_eq!(answered.try_recv(), Err(mpsc::TryRecvError::Empty), "the drop was answered while the session's end still ran");
        assert!(kernel.owners.take_event(&watch, &[]).is_none(), "$PROC_DOWN was sent while the session's end still ran");
        release.send(()).expect("the end waits");
        assert_eq!(answered.recv_timeout(Duration::from_secs(5)), Ok(Ok(())));
        assert_eq!(kernel.owners.take_event(&watch, &[]).map(|(event, _)| event), Some("DOWN".to_string()));
    }

    #[test]
    fn control_a_dropped_row_is_answered_at_once() {
        let (kernel, id) = with_row();
        let (done, answered) = mpsc::channel();
        kernel.begin_drop(&id, Box::new(move |answer| done.send(answer.map_err(|refused| refused.message)).expect("the test listens")));
        kernel.settle_host_work();
        assert_eq!(answered.try_recv(), Ok(Ok(())));
    }

    #[test]
    fn a_dropped_processs_record_is_removed_in_its_own_last_message() {
        let (kernel, id) = with_row();
        kernel.proc_command(&ProcCommand::Hold { id: id.clone() }, &ProcessId::Program).expect("held");
        let (done, answered) = mpsc::channel();
        let (seen, before) = mpsc::channel();
        let (asking, dropped) = (Arc::clone(&kernel), id.clone());
        kernel.post_host_run(None, false, Box::new(move |_| {
            asking.begin_drop(&dropped, Box::new(move |answer| done.send(answer.map_err(|refused| refused.message)).expect("the test listens")));
            seen.send(asking.records.holds(dropped.borrowed())).expect("the test listens");
        }));
        kernel.settle_host_work();
        assert_eq!(before.recv_timeout(Duration::from_secs(5)), Ok(true), "the asking turn removed another process's record");
        assert_eq!(answered.recv_timeout(Duration::from_secs(5)), Ok(Ok(())));
        assert!(!kernel.proc_exists(&id), "the dropped process is still there");
    }

    /// What `session` still holds: a record, a view, mounted traits, and whether it is ended.
    fn held_after_drop(dropped: &str, session: &str) -> (bool, usize, usize, bool) {
        let (kernel, _) = with_row();
        for name in ["ana", "bo"] {
            kernel.proc_command(&ProcCommand::Create { kind: "session".into(), key: name.into() }, &ProcessId::Program).expect("made");
            kernel.records.write_states_with(&ProcessId::viewer(name), |_| {});
            kernel.records.mark_scratch(name);
            kernel.mount_client(name, "Orbital", ["Trait"]);
        }
        let (done, answered) = mpsc::channel();
        let (asking, id) = (Arc::clone(&kernel), ProcessId::viewer(dropped));
        kernel.post_host_run(None, false, Box::new(move |_| {
            asking.begin_drop(&id, Box::new(move |answer| done.send(answer.map_err(|refused| refused.message)).expect("the test listens")));
        }));
        kernel.settle_host_work();
        assert_eq!(answered.recv_timeout(Duration::from_secs(5)), Ok(Ok(())));
        let key = orbital_core_base::session_key::SessionKey::viewer(session).expect("a viewer id");
        let held = kernel.records.holds(ProcessId::viewer(session).borrowed());
        let mounted = kernel.mount_ledger.read().held_for(&key);
        (held, kernel.records.view_held_for(&key), mounted, kernel.session_ended(session))
    }

    #[test]
    fn a_dropped_process_leaves_no_view_mount_or_render() {
        assert_eq!(held_after_drop("ana", "ana"), (false, 0, 0, true));
    }

    #[test]
    fn control_a_drop_leaves_another_sessions_view_and_mounts() {
        assert_eq!(held_after_drop("ana", "bo"), (true, 1, 1, false));
    }

    /// An idle row with a record and no created mailbox, retired as the drain of its next message retires it; answers how
    /// many monitors its mailbox still holds.
    fn monitors_after_retire(monitored: bool) -> Option<usize> {
        let (kernel, _) = with_row();
        kernel.records.write_states_with(&ProcessId::row("Line", "r8"), |_| {});
        let id = ProcessId::row("Line", "r8");
        if monitored {
            kernel.proc_command(&ProcCommand::Monitor { id: id.clone() }, &ProcessId::Program).expect("monitored");
        } else {
            kernel.owners.procs.with_or_new(&id, |_| ());
        }
        kernel.owners.rest(&id);
        kernel.owners.procs.with(&id, |proc| proc.monitors.len())
    }

    #[test]
    fn a_monitor_of_an_idle_row_outlives_the_rows_next_message() {
        assert_eq!(monitors_after_retire(true), Some(1));
    }

    #[test]
    fn control_an_idle_row_nobody_monitors_leaves_the_mailbox_table() {
        assert_eq!(monitors_after_retire(false), None);
    }

    #[test]
    fn a_drop_of_a_process_with_mail_queued_is_refused_at_once() {
        let (kernel, id) = with_row();
        kernel.proc_command(&ProcCommand::Hold { id: id.clone() }, &ProcessId::Program).expect("held");
        let post = ProcCommand::Post { id: id.clone(), trait_name: None, event: "PING".into(), payload: Value::Null, poster: Default::default(), op: None };
        kernel.proc_command(&post, &ProcessId::Program).expect("posted");
        let (done, answered) = mpsc::channel();
        kernel.begin_drop(&id, Box::new(move |answer| done.send(answer.map_err(|refused| refused.kind)).expect("the test listens")));
        assert_eq!(answered.try_recv(), Ok(Err("invalid")));
        assert!(kernel.records.holds(id.borrowed()), "a refused drop removed the record");
    }

    fn drop_then_maybe_post(mail: bool) -> (Result<(), &'static str>, bool) {
        let (kernel, id) = with_row();
        kernel.proc_command(&ProcCommand::Hold { id: id.clone() }, &ProcessId::Program).expect("held");
        let (done, answered) = mpsc::channel();
        let (asking, dropped) = (Arc::clone(&kernel), id.clone());
        kernel.post_host_run(None, false, Box::new(move |_| {
            asking.begin_drop(&dropped, Box::new(move |answer| done.send(answer.map_err(|refused| refused.kind)).expect("the test listens")));
            if mail {
                let post = ProcCommand::Post { id: dropped, trait_name: None, event: "PING".into(), payload: Value::Null, poster: Default::default(), op: None };
                asking.proc_command(&post, &ProcessId::Program).expect("posted behind the drop");
            }
        }));
        kernel.settle_host_work();
        let answer = answered.recv_timeout(Duration::from_secs(5)).expect("the drop answers");
        (answer, kernel.records.holds(id.borrowed()))
    }

    #[test]
    fn mail_arriving_before_the_drop_turn_answers_work_in_flight() {
        assert_eq!(drop_then_maybe_post(true), (Err("invalid"), true));
    }

    #[test]
    fn control_a_drop_with_no_mail_behind_it_removes_the_record() {
        assert_eq!(drop_then_maybe_post(false), (Ok(()), false));
    }

    /// Row `Line#r9` with a turn parked on an ask that holds nothing, as a keyed one leaves it.
    fn parked_for_a_keyed_ask() -> (Arc<RuntimeKernel>, ProcessId, HostParked) {
        let (kernel, id) = with_row();
        let turn = YieldedTurn { continuation: kernel.program_turn().idle_continuation(), held: None, what: "asked".into(), viewer: false, completion: false, session_turn: None, abandoned: false, resume: None, parked_ns: 0, asked: None, origin: Origin::root() };
        let parked = kernel.park_for_host(&kernel.mailbox_turn(kernel.owners.plain_message(id.clone())), turn, None, false);
        (kernel, id, parked)
    }

    // EXEC-METAL-8: a turn parked on a host ask is its process's work, keyed or not.
    #[test]
    fn a_drop_of_a_process_with_a_turn_parked_on_a_keyed_host_ask_is_refused() {
        let (kernel, id, parked) = parked_for_a_keyed_ask();
        let (done, answered) = mpsc::channel();
        kernel.begin_drop(&id, Box::new(move |answer| done.send(answer.map_err(|refused| refused.kind)).expect("the test listens")));
        assert_eq!(answered.try_recv(), Ok(Err("invalid")));
        parked.answer(Vec::new());
    }

    // The record outlives the check-out of its rest: at no moment has the process neither.
    #[test]
    fn a_drop_between_a_keyed_answer_and_the_mailing_of_its_rest_is_refused() {
        let (kernel, id, mut parked) = parked_for_a_keyed_ask();
        let rest = parked.rest_of(Ok(Vec::new())).expect("the turn is parked");
        let (done, answered) = mpsc::channel();
        kernel.begin_drop(&id, Box::new(move |answer| done.send(answer.map_err(|refused| refused.kind)).expect("the test listens")));
        assert_eq!(answered.try_recv(), Ok(Err("invalid")));
        parked.mail(rest);
        kernel.settle_host_work();
        drop_and_settle(&kernel, id);
    }

    #[test]
    fn control_a_drop_is_taken_once_the_keyed_host_ask_is_answered() {
        let (kernel, id, parked) = parked_for_a_keyed_ask();
        parked.answer(Vec::new());
        kernel.settle_host_work();
        drop_and_settle(&kernel, id);
    }

    #[test]
    fn control_a_process_dropping_itself_is_refused_at_once() {
        let (kernel, _) = with_row();
        let (done, answered) = mpsc::channel();
        let asking = Arc::clone(&kernel);
        kernel.post_host_run(Some("ana"), false, Box::new(move |_| {
            asking.begin_drop(&ProcessId::viewer("ana"), Box::new(move |answer| done.send(answer.map_err(|refused| refused.kind)).expect("the test listens")));
        }));
        kernel.settle_host_work();
        assert_eq!(answered.recv_timeout(Duration::from_secs(5)), Ok(Err("invalid")));
    }

    /// How far the wake counts of row `Line#r9` and of session `bob` moved when `ana`'s one hold was given back by
    /// `give_back`; `read` is whether the row's mailbox read that hold first.
    fn wakes_moved_by_giving_back_a_hold(read: bool, give_back: impl FnOnce(&Arc<RuntimeKernel>, ProcessId)) -> (u64, u64) {
        let kernel = with_sessions();
        let (holder, reader, bystander) = (ProcessId::viewer("ana"), ProcessId::row("Line", "r9"), ProcessId::viewer("bob"));
        kernel.proc_command(&ProcCommand::Hold { id: holder.clone() }, &ProcessId::Program).expect("held");
        if read {
            assert_eq!(kernel.owners.procs.with(&holder, |proc| proc.held_for(&reader)), Some(true), "ana holds");
        }
        let wakes = |id: &ProcessId| kernel.owners.procs.with(id, |proc| proc.wakes).expect("a made process keeps its mailbox");
        let before = (wakes(&reader), wakes(&bystander));
        give_back(&kernel, holder);
        (wakes(&reader) - before.0, wakes(&bystander) - before.1)
    }

    fn release(kernel: &Arc<RuntimeKernel>, holder: ProcessId) {
        kernel.proc_command(&ProcCommand::Release { id: holder }, &ProcessId::Program).expect("released");
    }

    // EXEC-CONC-15: the hold given back wakes the mailbox that read it, and looks at no other.
    #[test]
    fn a_released_hold_wakes_the_mailbox_that_read_it_and_no_other() {
        assert_eq!(wakes_moved_by_giving_back_a_hold(true, release), (1, 0));
    }

    #[test]
    fn control_a_released_hold_nobody_read_wakes_no_other_mailbox() {
        assert_eq!(wakes_moved_by_giving_back_a_hold(false, release), (0, 0));
    }

    #[test]
    fn a_drop_that_gives_back_its_submit_holds_wakes_the_mailbox_that_read_them() {
        assert_eq!(wakes_moved_by_giving_back_a_hold(true, drop_and_settle).0, 1);
    }

    /// Whether a `post` and a `drop` naming `id` are each read.
    fn commands_naming(id: &str) -> (bool, bool) {
        let value = |json: serde_json::Value| orbital_core_base::json_value::from_json_value::<Value>(&json).expect("a value");
        let post = value(serde_json::json!({ "post": { "id": id, "message": { "event": "PING" } } }));
        let drop = value(serde_json::json!({ "drop": { "id": id } }));
        (ProcCommand::read(&post).is_ok(), ProcCommand::read_drop(&drop).expect("a drop entry").is_ok())
    }

    // EXEC-STORE-4: a store driver's process answers row asks alone, so no proc command names it.
    #[test]
    fn a_proc_command_naming_a_store_driver_is_refused() {
        assert_eq!(commands_naming("store-driver:Rows"), (false, false));
    }

    #[test]
    fn control_a_proc_command_naming_a_row_is_read() {
        assert_eq!(commands_naming("Line#r9"), (true, true));
    }

    /// `ana`'s session with `Tab` mounted, whose state her record holds.
    fn with_a_sessions_trait() -> (Arc<RuntimeKernel>, ProcessId) {
        let kernel = with_sessions();
        kernel.register_schema(orbital_core_base::json_value::from_json_value(&serde_json::json!({ "name": "p", "typeContractVersion": 1, "orbitals": [{ "name": "O",
            "entity": { "name": "E", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Tab", "linkedEntity": "E", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Tab" }] }] }] })).unwrap()).unwrap();
        kernel.records.write_states_with(&ProcessId::viewer("ana"), |_| {});
        (kernel, ProcessId::part("ana", "Tab"))
    }

    // Pillar 1: a session's trait keeps its state in the session's record, so its process is never dropped apart from it.
    #[test]
    fn a_sessions_trait_is_not_dropped_apart_from_its_session() {
        let (kernel, tab) = with_a_sessions_trait();
        let (sent, heard) = mpsc::channel();
        kernel.begin_drop(&tab, Box::new(move |answer| sent.send(answer).unwrap()));
        assert_eq!(heard.recv().unwrap().unwrap_err().kind, "invalid");
        assert!(kernel.records.holds(ProcessId::viewer("ana").borrowed()), "the session lost its record");
        assert_eq!(kernel.proc_missing(&ProcessId::part("ana", "Nobody")).unwrap_err().kind, "not-found");
    }

    #[test]
    fn control_a_session_is_dropped_with_its_traits() {
        let (kernel, _) = with_a_sessions_trait();
        drop_and_settle(&kernel, ProcessId::viewer("ana"));
        assert!(!kernel.records.holds(ProcessId::viewer("ana").borrowed()));
    }
}
