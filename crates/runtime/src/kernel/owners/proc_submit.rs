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
        record([("kind", Value::string(self.kind)), ("message", Value::string(self.message.as_str()))])
    }
}

fn record<const N: usize>(fields: [(&str, Value); N]) -> Value {
    Value::object(fields.into_iter().map(|(key, value)| (key.into(), value)).collect::<ValueMap>())
}

/// One command of a `proc/submit` list, read and checked.
#[derive(Debug, Clone)]
pub(crate) enum ProcCommand {
    Create { kind: String, key: String },
    Drop { id: ProcessId },
    Post { id: ProcessId, trait_name: Option<String>, event: String, payload: Value },
    Take { id: ProcessId, kind: Option<String>, except: Vec<String> },
    Hold { id: ProcessId },
    Release { id: ProcessId },
    Monitor { id: ProcessId },
}

pub(super) fn process(spelled: &str) -> Result<ProcessId, String> {
    ProcessId::parse(spelled).ok_or_else(|| format!("`{spelled}` names no process; write program, session:<viewer>, <trait>#<row> or store-call:<key>"))
}

impl ProcCommand {
    /// The proc kind the command needs a grant for.
    pub(crate) fn kind(&self) -> ProcKind {
        match self {
            ProcCommand::Create { .. } => ProcKind::Create,
            ProcCommand::Drop { .. } => ProcKind::Drop,
            ProcCommand::Post { .. } => ProcKind::Post,
            ProcCommand::Take { .. } => ProcKind::Take,
            ProcCommand::Hold { .. } => ProcKind::Hold,
            ProcCommand::Release { .. } => ProcKind::Release,
            ProcCommand::Monitor { .. } => ProcKind::Monitor,
        }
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
            "drop" => {
                let read = ProcSubmitDrop::read(body).map_err(refused)?;
                (ProcCommand::Drop { id: process(&read.id)? }, read.guest)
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
                (ProcCommand::Post { id: process(&read.id)?, trait_name: read.r#trait, event, payload }, read.guest)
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
        self.deliver_proc_down(id, monitors, reason, error);
    }

    fn deliver_proc_down(&self, id: &ProcessId, monitors: Vec<ProcessId>, reason: &str, error: Option<&str>) {
        if monitors.is_empty() {
            return;
        }
        let mut fields = vec![("id", Value::string(id.spelled().as_str())), ("reason", Value::string(reason))];
        if let Some(error) = error {
            fields.push(("error", Value::string(error)));
        }
        let payload = Value::object(fields.into_iter().map(|(key, value)| (key.into(), value)).collect::<ValueMap>());
        let mut heard = Vec::new();
        self.program_turn().collect_listener_targets(&BusEventSource::default(), "", orbital_core_base::bus_event::PROC_DOWN_EVENT, &payload, &[], &mut heard);
        for monitor in monitors {
            for item in &heard {
                let trait_name = item.trait_name.as_str();
                let (at, context, to) = match &monitor {
                    ProcessId::Row(owner, row) if self.row_owner(trait_name) == *owner => {
                        (Some(Box::new((item.trait_name.clone(), row.clone()))), Arc::new(crate::kernel::viewer_dispatch::RunContext::detached()), monitor.clone())
                    }
                    ProcessId::Program if self.program_wide(trait_name) => (None, Arc::new(crate::kernel::viewer_dispatch::RunContext::detached()), monitor.clone()),
                    ProcessId::Session(session) if !self.program_wide(trait_name) => {
                        let context = crate::kernel::viewer_dispatch::RunContext::detached().resumed_as(Some(Arc::from(session.as_str())), None, false, false, true);
                        (None, Arc::new(context), monitor.clone())
                    }
                    _ => continue,
                };
                let mut item = item.clone();
                if let Some(at) = &at {
                    item.row = Some(at.1.clone());
                    item.listen_key = None;
                }
                let sent = SentUnit { item, at, visited: Default::default(), steps: 0, memory: Default::default(), context, ticket: None };
                self.owners.mail(to, OwnerMessage::Deliver(Box::new(sent)));
            }
        }
    }

    /// The id of the identity row `@user.id` reads in `session`: the subject it is signed in as; `None` for a session with no signed-in member.
    fn session_subject(&self, session: &str) -> Option<Arc<str>> {
        let key = orbital_core_base::session_key::SessionKey::viewer(session).ok()?;
        match self.records.identity(&key)? {
            super::super::identity_session::IdentityBinding::Subject { subject, .. } => Some(subject),
            super::super::identity_session::IdentityBinding::Anonymous => None,
        }
    }

    /// A session ends (EXEC-DIST-20): each program-wide trait that listens for `$SESSION_FREED` is sent `{ clientId, userId? }` through
    /// the program's mailbox, in declared order, before the session's drop begins. A trait with one instance per session hears nothing: its instance goes with the session.
    pub(crate) fn notify_session_freed(&self, session: &str) {
        let mut fields = vec![("clientId".into(), Value::string(session))];
        if let Some(subject) = self.session_subject(session) {
            fields.push(("userId".into(), Value::string(subject.as_ref())));
        }
        let payload = Value::object(fields.into_iter().collect::<ValueMap>());
        let mut heard = Vec::new();
        self.program_turn().collect_listener_targets(&BusEventSource::default(), "", orbital_core_base::bus_event::SESSION_FREED_EVENT, &payload, &[], &mut heard);
        for item in heard {
            if !self.program_wide(item.trait_name.as_str()) {
                continue;
            }
            let context = Arc::new(crate::kernel::viewer_dispatch::RunContext::detached());
            let sent = SentUnit { item, at: None, visited: Default::default(), steps: 0, memory: Default::default(), context, ticket: None };
            self.owners.mail(ProcessId::Program, OwnerMessage::Deliver(Box::new(sent)));
        }
    }

    /// Whether this kernel holds the process `id` names: its program, a mailbox in the pool or a record.
    fn proc_exists(&self, id: &ProcessId) -> bool {
        matches!(id, ProcessId::Program) || self.owners.procs.with(id, |_| ()).is_some() || self.records.holds(id.key_ref())
    }

    pub(super) fn proc_missing(&self, id: &ProcessId) -> Result<(), ProcFailure> {
        if self.proc_exists(id) {
            Ok(())
        } else {
            Err(ProcFailure::new("not-found", format!("no process {}", id.spelled())))
        }
    }

    /// Run one `proc/submit` command on this kernel's processes for `asker`. Grants are the caller's to check.
    pub(crate) fn proc_command(&self, command: &ProcCommand, asker: &ProcessId) -> Result<Value, ProcFailure> {
        let pool = &self.owners;
        match command {
            ProcCommand::Create { kind, key } => {
                let id = match kind.as_str() {
                    "session" => {
                        orbital_core_base::session_key::SessionKey::of(Some(key.as_str())).map_err(|_| ProcFailure::new("invalid", format!("`{key}` is not a session's key")))?;
                        ProcessId::Session(key.clone())
                    }
                    "row" => match ProcessId::parse(key) {
                        Some(id @ ProcessId::Row(..)) => id,
                        _ => return Err(ProcFailure::new("invalid", format!("a row's key is <trait>#<row>, not `{key}`"))),
                    },
                    "store-call" if !key.is_empty() => ProcessId::StoreCall(key.clone()),
                    other => return Err(ProcFailure::new("invalid", format!("a `{other}` process with key `{key}` cannot be made"))),
                };
                if self.proc_exists(&id) {
                    return Err(ProcFailure::new("exists", format!("process {} already exists", id.spelled())));
                }
                pool.procs.with_or_new(&id, |proc| proc.created = true);
                Ok(record([("id", Value::string(id.spelled().as_str()))]))
            }
            ProcCommand::Drop { id } => {
                if matches!(id, ProcessId::Program) {
                    return Err(ProcFailure::new("invalid", "the program's process lives as long as the program"));
                }
                self.proc_missing(id)?;
                let mut monitors = Vec::new();
                let ended = pool.procs.with(id, |proc| {
                    if !proc.queue.is_empty() || proc.queued || proc.asking > 0 || proc.starting > 0 || !proc.instances.is_empty() || proc.held > proc.holds_made {
                        return Err(ProcFailure::new("invalid", format!("process {} has work in flight: its queue, a parked turn or an ask", id.spelled())));
                    }
                    while proc.holds_made > 0 {
                        proc.hold_down();
                        proc.holds_made -= 1;
                    }
                    proc.created = false;
                    monitors = std::mem::take(&mut proc.monitors);
                    Ok(())
                });
                ended.unwrap_or(Ok(()))?;
                pool.procs.retire(id);
                self.records.drop_process(id.key_ref());
                self.deliver_proc_down(id, monitors, "ended", None);
                Ok(Value::object(ValueMap::default()))
            }
            ProcCommand::Post { id, trait_name, event, payload } => {
                self.proc_missing(id)?;
                let detached = || Arc::new(crate::kernel::viewer_dispatch::RunContext::detached());
                let need_trait = || trait_name.as_deref().ok_or_else(|| ProcFailure::new("invalid", format!("post: {} needs a `trait` to deliver to", id.spelled())));
                let declared = |name: &str| if self.program().trait_definitions.contains_key(name) { Ok(()) } else { Err(ProcFailure::new("invalid", format!("post: `{name}` is no trait of this program"))) };
                let sent = match id {
                    ProcessId::Row(owner, row) => {
                        if trait_name.as_ref().is_some_and(|given| given != owner) {
                            return Err(ProcFailure::new("invalid", format!("post: {} is a row of `{owner}`, not of `{}`", id.spelled(), trait_name.as_deref().unwrap_or_default())));
                        }
                        let delivery = crate::effects::response::delivery_record_value(event, payload, &self.emit_source(owner));
                        SentUnit::posted(owner, row, event, payload.clone(), delivery)
                    }
                    ProcessId::Program => {
                        let name = need_trait()?;
                        declared(name)?;
                        let delivery = crate::effects::response::delivery_record_value(event, payload, &self.emit_source(name));
                        SentUnit::posted_to(name, None, event, payload.clone(), delivery, detached())
                    }
                    ProcessId::Session(session) => {
                        let name = need_trait()?;
                        declared(name)?;
                        let delivery = crate::effects::response::delivery_record_value(event, payload, &self.emit_source(name));
                        let context = crate::kernel::viewer_dispatch::RunContext::detached().resumed_as(Some(Arc::from(session.as_str())), None, false, false, true);
                        SentUnit::posted_to(name, None, event, payload.clone(), delivery, Arc::new(context))
                    }
                    ProcessId::StoreCall(_) => {
                        return Err(ProcFailure::new("invalid", format!("post: {} is not a trait's process; only a row, the program or a session takes an event", id.spelled())));
                    }
                };
                if !pool.post(id.clone(), OwnerMessage::Deliver(Box::new(sent))) {
                    return Err(ProcFailure::new("mailbox-full", format!("the mailbox of {} is full ({MAILBOX_BOUND} messages waiting): the message was refused", id.spelled())));
                }
                Ok(Value::object(ValueMap::default()))
            }
            ProcCommand::Take { id, kind, except } => {
                if let Some(kind) = kind {
                    return Err(ProcFailure::new("invalid", format!("take: a `{kind}` message is the kernel's own work, and taking it would strand its caller; only an event is taken")));
                }
                self.proc_missing(id)?;
                Ok(match pool.take_event(id, except) {
                    None => Value::Null,
                    Some((event, payload)) => record([("event", Value::string(event.as_str())), ("payload", payload)]),
                })
            }
            ProcCommand::Hold { id } => {
                self.proc_missing(id)?;
                pool.procs.with_or_new(id, |proc| {
                    proc.hold_up();
                    proc.holds_made += 1;
                });
                Ok(Value::object(ValueMap::default()))
            }
            ProcCommand::Release { id } => {
                self.proc_missing(id)?;
                let released = pool.procs.with(id, |proc| {
                    if proc.holds_made == 0 {
                        return false;
                    }
                    proc.hold_down();
                    proc.holds_made -= 1;
                    true
                });
                if released != Some(true) {
                    return Err(ProcFailure::new("invalid", format!("process {} has no hold that a proc/submit hold took", id.spelled())));
                }
                pool.procs.retire(id);
                std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
                pool.wake_after_turn(id);
                Ok(Value::object(ValueMap::default()))
            }
            ProcCommand::Monitor { id } => {
                self.proc_missing(id)?;
                pool.procs.with_or_new(id, |proc| {
                    if !proc.monitors.contains(asker) {
                        proc.monitors.push(asker.clone());
                    }
                });
                Ok(Value::object(ValueMap::default()))
            }
        }
    }
}
