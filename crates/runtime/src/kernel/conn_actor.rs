//! A TLS socket's connection actor (EXEC-HTTP-7, P-058 Phase 4): the socket's one live session, the plaintext it
//! decrypted and has not delivered, and the send and the receive in flight, each one at a time and held by the owner
//! that asked. A program's operation reaches it as a call whose answer the asking step journals, so a replayed step
//! never touches the socket again. Every handler is a state change that names its next raw ask; none waits on I/O.

use crate::resumable::OwnerLabel;
use crate::tls::session::{Poll, TlsClient};
use orbital_core_base::os::{OsError, OsErrorKind, OsOp};
use orbital_core_base::sync::Mutex;
use orbital_core_base::value::{Value, ValueMap};
use std::collections::HashMap;

const RECV_BYTES: f64 = 16384.0;

/// The refusal an operation meets on a socket another owner has an operation in flight on (EXEC-HTTP-7): it names
/// the holder, its operation, key and whether it is parked, and the asker.
pub(crate) fn in_use(sock: i64, op: OsOp, holder: &OwnerLabel, held: OsOp, key: Option<&str>, parked: bool, asker: &OwnerLabel) -> OsError {
    let key = key.map(|key| format!(" key {}", crate::resumable::program_call_key(key))).unwrap_or_default();
    let parked = if parked { ", parked" } else { "" };
    let holder = format!("{holder} ({}{key}{parked})", held.name());
    tracing::warn!(sock, op = op.name(), holder = %holder, asker = %asker, "socket refused: another owner has an operation in flight on it");
    OsError::new(OsErrorKind::Invalid, format!("{}: socket {sock} is in use by {holder}; asked by {asker}", op.name()))
}

/// The two directions of a socket: a close takes the sending one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Side {
    Send,
    Recv,
}

/// A program's operation on the socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Traffic {
    Send { plain: usize },
    Recv { count: usize },
    Close,
}

impl Traffic {
    pub(crate) fn side(self) -> Side {
        match self {
            Traffic::Recv { .. } => Side::Recv,
            Traffic::Send { .. } | Traffic::Close => Side::Send,
        }
    }

    pub(crate) fn op(self) -> OsOp {
        match self {
            Traffic::Send { .. } => OsOp::Send,
            Traffic::Recv { .. } => OsOp::Recv,
            Traffic::Close => OsOp::Close,
        }
    }
}

/// What an operation does next: one raw ask of the host, or its program outcome.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ConnStep {
    Ask { op: OsOp, args: Vec<Value> },
    Done(Result<Value, OsError>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Raw {
    Send,
    Recv,
    Alert,
    Close,
}

struct Op {
    traffic: Traffic,
    owner: Option<OwnerLabel>,
    key: Option<String>,
    parked: bool,
    raw: Option<Raw>,
    failure: Option<OsError>,
}

/// How a session ended: closed by its program, or failed (the raw socket is closed either way).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ended {
    Closed,
    Failed,
}

struct State {
    client: TlsClient,
    sock: Value,
    inbox: Vec<u8>,
    eof_seen: bool,
    send: Option<Op>,
    recv: Option<Op>,
    /// Ciphertext the receiving side produced while a raw send was out: written next, behind it.
    queued: Vec<u8>,
    failing: bool,
    ended: Option<Ended>,
    /// The host confirmed the raw socket closed.
    raw_closed: bool,
}

pub(crate) struct Conn {
    sock: i64,
    state: Mutex<State>,
}

fn record(entries: impl IntoIterator<Item = (&'static str, Value)>) -> Value {
    Value::object(ValueMap::from_iter(entries.into_iter().map(|(k, v)| (k.into(), v))))
}

fn closed(op: OsOp) -> OsError {
    OsError::new(OsErrorKind::Closed, format!("{}: not an open socket", op.name()))
}

impl Conn {
    pub(crate) fn new(sock: i64, client: TlsClient, inbox: Vec<u8>, eof_seen: bool) -> Self {
        Self {
            sock,
            state: Mutex::new(State {
                client,
                sock: Value::Number(sock as f64),
                inbox,
                eof_seen,
                send: None,
                recv: None,
                queued: Vec::new(),
                failing: false,
                ended: None,
                raw_closed: false,
            }),
        }
    }

    pub(crate) fn raw_closed(&self) -> bool {
        self.state.lock().raw_closed
    }

    pub(crate) fn note_raw_closed(&self, confirmed: bool) {
        let mut state = self.state.lock();
        state.raw_closed = state.raw_closed || confirmed;
    }

    /// End the session when an operation in flight on it is held by an owner `ends` names: the owner ended, so the
    /// session no longer matches what the wire will carry. Answers the host keys of the operations it ended.
    pub(crate) fn end_holder(&self, ends: &dyn Fn(Option<&OwnerLabel>) -> bool) -> Option<Vec<String>> {
        let mut state = self.state.lock();
        if !state.send.iter().chain(state.recv.iter()).any(|op| ends(op.owner.as_ref())) {
            return None;
        }
        let keys = state.send.take().into_iter().chain(state.recv.take()).filter_map(|op| op.key).collect();
        state.failing = true;
        state.ended = Some(Ended::Failed);
        Some(keys)
    }

    pub(crate) fn sock(&self) -> i64 {
        self.sock
    }

    pub(crate) fn ended(&self) -> Option<Ended> {
        self.state.lock().ended
    }

    /// The operations in flight on the socket.
    pub(crate) fn in_flight(&self) -> usize {
        let state = self.state.lock();
        usize::from(state.send.is_some()) + usize::from(state.recv.is_some())
    }

    /// The refusal `traffic` asked by `asker` meets: another owner's operation in flight, one of the same direction,
    /// or a session that has ended.
    #[cfg(test)]
    pub(crate) fn refusal(&self, traffic: Traffic, asker: Option<&OwnerLabel>) -> Option<OsError> {
        let state = self.state.lock();
        state.refusal(self.sock, traffic, asker)
    }

    /// Begin `traffic` for `asker`; `plain` is a send's plaintext.
    pub(crate) fn begin(&self, traffic: Traffic, plain: &[u8], asker: Option<&OwnerLabel>, key: Option<&str>) -> ConnStep {
        let mut state = self.state.lock();
        if let Some(refused) = state.refusal(self.sock, traffic, asker) {
            return ConnStep::Done(Err(refused));
        }
        if let Traffic::Recv { count } = traffic {
            if !state.inbox.is_empty() {
                return ConnStep::Done(Ok(state.deliver(count)));
            }
        }
        let op = Op { traffic, owner: asker.cloned(), key: key.map(str::to_string), parked: false, raw: None, failure: None };
        match traffic.side() {
            Side::Send => state.send = Some(op),
            Side::Recv => state.recv = Some(op),
        }
        match traffic {
            Traffic::Send { .. } => state.client.write(plain),
            Traffic::Close => state.client.close(),
            Traffic::Recv { .. } => {}
        }
        state.pump(traffic.side())
    }

    /// The host deferred the first raw ask of the operation on `side`: it is parked under its key until the host's
    /// outcome comes back through [`Self::answer`].
    pub(crate) fn mark_parked(&self, side: Side) {
        if let Some(op) = self.state.lock().op_mut(side) {
            op.parked = true;
        }
    }

    /// The host's outcome of the raw ask the operation on `side` made.
    pub(crate) fn answer(&self, side: Side, raw: Result<Value, OsError>) -> ConnStep {
        let mut state = self.state.lock();
        state.answer(side, raw)
    }

    /// The owner of the operation on `side` will never hear its raw answer (its dispatch was dropped while the ask was
    /// out, or its parked key was cancelled): the session no longer matches the wire, so it ends. `true` when it ended.
    pub(crate) fn abandon(&self, side: Side) -> bool {
        let mut state = self.state.lock();
        if state.op_mut(side).is_some_and(|op| op.raw.is_some()) {
            state.send = None;
            state.recv = None;
            state.failing = true;
            state.ended = Some(Ended::Failed);
            return true;
        }
        false
    }
}

impl State {
    fn op_mut(&mut self, side: Side) -> Option<&mut Op> {
        match side {
            Side::Send => self.send.as_mut(),
            Side::Recv => self.recv.as_mut(),
        }
    }

    fn take_op(&mut self, side: Side) -> Option<Op> {
        match side {
            Side::Send => self.send.take(),
            Side::Recv => self.recv.take(),
        }
    }

    fn refusal(&self, sock: i64, traffic: Traffic, asker: Option<&OwnerLabel>) -> Option<OsError> {
        let op = traffic.op();
        if self.failing || self.ended.is_some() {
            return Some(closed(op));
        }
        if let Some(asker) = asker {
            let holder = [&self.send, &self.recv].into_iter().flatten().find_map(|held| match &held.owner {
                Some(owner) if owner != asker => Some((owner, held)),
                _ => None,
            });
            if let Some((owner, held)) = holder {
                return Some(in_use(sock, op, owner, held.traffic.op(), held.key.as_deref(), held.parked, asker));
            }
        }
        let busy = match traffic.side() {
            Side::Send => self.send.is_some(),
            Side::Recv => self.recv.is_some(),
        };
        busy.then(|| OsError::new(OsErrorKind::Invalid, format!("{}: a TLS operation of this direction is pending on the socket", op.name())))
    }

    fn deliver(&mut self, count: usize) -> Value {
        let taken = self.inbox.len().min(count);
        let data: Vec<u8> = self.inbox.drain(..taken).collect();
        record([("data", Value::bytes(data)), ("eof", Value::Bool(false))])
    }

    fn raw_ask(&mut self, side: Side, raw: Raw, op: OsOp, args: Vec<Value>) -> ConnStep {
        if let Some(held) = self.op_mut(side) {
            held.raw = Some(raw);
        }
        ConnStep::Ask { op, args }
    }

    fn pump(&mut self, side: Side) -> ConnStep {
        loop {
            let Some(traffic) = self.op_mut(side).map(|op| op.traffic) else {
                return ConnStep::Done(Err(OsError::new(OsErrorKind::Tls, "tls: no operation is in flight on this side")));
            };
            if side == Side::Send && !self.queued.is_empty() {
                let bytes = std::mem::take(&mut self.queued);
                let sock = self.sock.clone();
                return self.raw_ask(side, Raw::Send, OsOp::Send, vec![sock, Value::bytes(bytes)]);
            }
            let poll = match self.client.poll() {
                Ok(poll) => poll,
                Err(error) => return self.fail(side, error.to_string(), None),
            };
            match (poll, traffic) {
                (Poll::Transmit(bytes), _) => {
                    if side == Side::Recv && self.send.as_ref().is_some_and(|op| op.raw.is_some()) {
                        self.queued.extend_from_slice(&bytes);
                        continue;
                    }
                    let sock = self.sock.clone();
                    return self.raw_ask(side, Raw::Send, OsOp::Send, vec![sock, Value::bytes(bytes)]);
                }
                (Poll::Plaintext(bytes), Traffic::Recv { count }) => {
                    self.inbox.extend_from_slice(&bytes);
                    self.recv = None;
                    return ConnStep::Done(Ok(self.deliver(count)));
                }
                (Poll::Plaintext(bytes), _) => self.inbox.extend_from_slice(&bytes),
                (Poll::Idle, Traffic::Send { plain }) => {
                    self.send = None;
                    return ConnStep::Done(Ok(record([("bytes", Value::Number(plain as f64))])));
                }
                (Poll::Idle | Poll::Closed, Traffic::Close) => {
                    let sock = self.sock.clone();
                    return self.raw_ask(side, Raw::Close, OsOp::Close, vec![sock]);
                }
                (Poll::Idle, Traffic::Recv { .. }) if self.eof_seen => {
                    return self.fail(side, "tls: the peer closed the connection without a close_notify".to_string(), None);
                }
                (Poll::Idle | Poll::NeedInbound, Traffic::Recv { .. }) => {
                    let sock = self.sock.clone();
                    return self.raw_ask(side, Raw::Recv, OsOp::Recv, vec![sock, Value::Number(RECV_BYTES)]);
                }
                (Poll::NeedInbound, _) => {
                    return self.fail(side, "tls: the session needs inbound bytes before it can send".to_string(), None);
                }
                (Poll::Closed, Traffic::Recv { .. }) => {
                    self.recv = None;
                    return ConnStep::Done(Ok(record([("data", Value::string("")), ("eof", Value::Bool(true))])));
                }
                (Poll::Closed, Traffic::Send { .. }) => {
                    return self.fail(side, "tls: the peer closed the connection".to_string(), None);
                }
            }
        }
    }

    fn answer(&mut self, side: Side, raw: Result<Value, OsError>) -> ConnStep {
        let Some(op) = self.op_mut(side) else {
            let op = if side == Side::Recv { OsOp::Recv } else { OsOp::Send };
            return ConnStep::Done(Err(closed(op)));
        };
        let pending = op.raw.take();
        let program_op = op.traffic.op();
        if pending == Some(Raw::Close) && raw.as_ref().map_or_else(|error| error.kind == OsErrorKind::Closed, |_| true) {
            self.raw_closed = true;
        }
        match (pending, raw) {
            (Some(Raw::Alert), _) => {
                let sock = self.sock.clone();
                self.raw_ask(side, Raw::Close, OsOp::Close, vec![sock])
            }
            (Some(Raw::Close), _) => {
                let op = self.take_op(side);
                let failure = op.and_then(|op| op.failure);
                self.send = None;
                self.recv = None;
                match failure {
                    Some(error) => {
                        self.ended = Some(Ended::Failed);
                        ConnStep::Done(Err(error))
                    }
                    None => {
                        self.ended = Some(Ended::Closed);
                        ConnStep::Done(Ok(record([])))
                    }
                }
            }
            (_, _) if self.failing => {
                self.take_op(side);
                ConnStep::Done(Err(closed(program_op)))
            }
            (Some(Raw::Send), Ok(_)) => self.pump(side),
            (Some(Raw::Recv), Ok(reply)) => self.received(reply),
            (Some(Raw::Recv), Err(error)) if error.kind == OsErrorKind::Timeout => {
                self.recv = None;
                ConnStep::Done(Err(error))
            }
            (Some(Raw::Send | Raw::Recv), Err(error)) => {
                let message = error.message.clone();
                self.fail(side, message, Some(error))
            }
            (None, _) => self.fail(side, "tls: an answer arrived with no ask outstanding".to_string(), None),
        }
    }

    fn received(&mut self, reply: Value) -> ConnStep {
        let Value::Object(fields) = reply else {
            return self.fail(Side::Recv, "tls: os/recv did not answer an object".to_string(), None);
        };
        match fields.get("data") {
            Some(data @ (Value::String(_) | Value::Bytes(_))) => match data.bytes_view() {
                Ok(bytes) => self.client.feed(&bytes),
                Err(error) => return self.fail(Side::Recv, format!("tls: os/recv data is not bytes: {error}"), None),
            },
            _ => return self.fail(Side::Recv, "tls: os/recv answered no data".to_string(), None),
        }
        if matches!(fields.get("eof"), Some(Value::Bool(true))) {
            self.client.feed_eof();
            self.eof_seen = true;
        }
        self.pump(Side::Recv)
    }

    /// End the session: send the alert the session owes, close the raw socket, then answer `side`'s operation with the
    /// failure. The other side's operation answers `closed`.
    fn fail(&mut self, side: Side, message: String, host_error: Option<OsError>) -> ConnStep {
        self.failing = true;
        let alert = self.client.take_alert();
        let sock = self.sock.clone();
        let Some(op) = self.op_mut(side) else {
            self.ended = Some(Ended::Failed);
            return ConnStep::Done(Err(OsError::new(OsErrorKind::Tls, message)));
        };
        let error = host_error.unwrap_or_else(|| OsError::new(OsErrorKind::Tls, format!("{}: {message}", op.traffic.op().name())));
        op.failure = Some(error);
        if alert.is_empty() {
            return self.raw_ask(side, Raw::Close, OsOp::Close, vec![sock]);
        }
        self.raw_ask(side, Raw::Alert, OsOp::Send, vec![sock, Value::bytes(alert)])
    }
}

/// A plain socket's operations in flight, each held by the owner that asked (EXEC-HTTP-7). A plain socket has no
/// session, so a socket is listed only while an operation on it is in flight: the first one lists it, the last to end
/// unlists it. Any number of one owner's operations may be in flight at once, as the host allows; another owner's is
/// refused.
#[derive(Default)]
pub(crate) struct PlainHolds {
    next: u64,
    held: HashMap<i64, Vec<Hold>>,
}

struct Hold {
    id: u64,
    op: OsOp,
    owner: Option<OwnerLabel>,
    key: Option<String>,
    parked: bool,
}

impl PlainHolds {
    /// Hold `sock` for `asker`'s `op`; the hold's id ends it.
    pub(crate) fn begin(&mut self, sock: i64, op: OsOp, asker: Option<&OwnerLabel>, key: Option<&str>) -> Result<u64, OsError> {
        let held = self.held.entry(sock).or_default();
        if let Some(asker) = asker {
            let other = held.iter().find_map(|hold| match &hold.owner {
                Some(owner) if owner != asker => Some((owner, hold)),
                _ => None,
            });
            if let Some((owner, hold)) = other {
                let refused = in_use(sock, op, owner, hold.op, hold.key.as_deref(), hold.parked, asker);
                if held.is_empty() {
                    self.held.remove(&sock);
                }
                return Err(refused);
            }
        }
        self.next += 1;
        held.push(Hold { id: self.next, op, owner: asker.cloned(), key: key.map(str::to_string), parked: false });
        Ok(self.next)
    }

    pub(crate) fn park(&mut self, sock: i64, id: u64) {
        if let Some(hold) = self.held.get_mut(&sock).and_then(|held| held.iter_mut().find(|hold| hold.id == id)) {
            hold.parked = true;
        }
    }

    pub(crate) fn end(&mut self, sock: i64, id: u64) {
        if let Some(held) = self.held.get_mut(&sock) {
            held.retain(|hold| hold.id != id);
            if held.is_empty() {
                self.held.remove(&sock);
            }
        }
    }

    /// The socket closed: every hold on it ends. Answers the host keys they held.
    pub(crate) fn end_socket(&mut self, sock: i64) -> Vec<String> {
        self.held.remove(&sock).unwrap_or_default().into_iter().filter_map(|hold| hold.key).collect()
    }

    /// End every socket an owner `ends` names holds: answers each socket with the host keys of every hold it had.
    pub(crate) fn end_holders(&mut self, ends: &dyn Fn(Option<&OwnerLabel>) -> bool) -> Vec<(i64, Vec<String>)> {
        let ended: Vec<i64> = self.held.iter().filter(|(_, held)| held.iter().any(|hold| ends(hold.owner.as_ref()))).map(|(sock, _)| *sock).collect();
        ended.into_iter().map(|sock| (sock, self.end_socket(sock))).collect()
    }

    pub(crate) fn count(&self) -> usize {
        self.held.values().map(Vec::len).sum()
    }
}
