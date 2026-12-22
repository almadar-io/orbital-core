//! EXEC-HTTP-7: TLS on `os/*` sockets belongs to the kernel. `os/tls-upgrade` (and the TLS argument of
//! `os/tcp-connect`) runs the client handshake; from then on the program's `os/send`, `os/recv` and `os/close` on that
//! socket carry plaintext. The host keeps only the raw socket.
//!
//! Each socket's session lives in its connection actor ([`super::conn_actor::Conn`]). A program's operation on it is a
//! socket call: the step journals the call as the program made it, the dispatch hands it to the actor in a socket leg
//! whose raw asks are the dispatch's own, and the actor's answer is journaled under the call, so a replayed step reads
//! it and never reaches the socket again. A keyed, routed send or receive whose first raw ask the host defers
//! (EXEC-QUEUE-10) parks under its key; the host's raw outcome reaches [`RuntimeKernel::tls_complete`], which hands it
//! to the actor until the operation ends.
//!
//! A plain socket's operation is a socket call too, its one raw ask the program's own: the kernel only holds the socket
//! for the asking owner while the operation is in flight ([`super::conn_actor::PlainHolds`]). An owner that ends with
//! an operation in flight on a socket has that socket closed by the kernel ([`TlsSockets::end_holders`]).

use super::*;
use super::conn_actor::{Conn, ConnStep, Ended, PlainHolds, Side, Traffic};
use super::resumable::{Exchange, IoAnswer, IoRequest, OwnerLabel, SocketCall, AWAITING_HOST};
use crate::driver::{Driver, DriverAnswer, DriverAsk, DriverStep};
use crate::tls::session::{roots_from_pem, web_roots};
use crate::tls::{TlsEvent, TlsStream};
use orbital_core_base::os::OsOp;
use orbital_core_base::secret::Secret;
use orbital_core_base::os_grants::NetKind;
use orbital_core_base::sync::Mutex;
use rustls::RootCertStore;
use std::collections::HashSet;
use std::ops::ControlFlow;

/// How many tombstones of sockets the host confirmed closed are kept; past it the oldest goes, and an operation on its
/// id meets the host's own `closed`.
const CLOSED_TOMBSTONES: usize = 1024;

/// The kernel's sockets: each TLS socket's connection actor, each plain socket's operations in flight, the operations
/// parked on a deferred raw ask by host key, the sockets whose TLS session ended other than by the program's close, and
/// the host that closes a raw socket for the kernel.
#[derive(Default)]
pub(crate) struct TlsSockets {
    conns: Mutex<HashMap<i64, Arc<Conn>>>,
    parks: Mutex<HashMap<String, Park>>,
    /// An op on one answers `closed` and never reaches the host as plaintext; the program's `os/close` of the id ends
    /// it (host ids are never reused).
    tombstones: Mutex<Tombstones>,
    plain: Mutex<PlainHolds>,
    /// Every socket id the program's `os/tcp-connect` answered and its `os/close` has not yet ended (EXEC-CONC-7).
    opened: Mutex<HashSet<i64>>,
    /// The host keys of the listening streams the program opened, with the listener socket each holds: a connection such
    /// a stream delivers is a socket the program owns.
    listeners: Mutex<HashMap<String, i64>>,
    host: crate::kernel::handle_slot::HandleSlot<dyn SessionPending>,
}

/// Tombstoned socket ids: `open` ones the host has not confirmed closed are kept until the program closes the id;
/// `closed` ones (the host confirmed the raw close) are bounded by [`CLOSED_TOMBSTONES`], oldest first out.
#[derive(Default)]
struct Tombstones {
    open: HashSet<i64>,
    closed: HashSet<i64>,
    order: VecDeque<i64>,
}

impl Tombstones {
    fn insert(&mut self, sock: i64) -> bool {
        self.closed.remove(&sock);
        self.open.insert(sock)
    }

    /// Answers the id the bound dropped, if any.
    fn insert_closed(&mut self, sock: i64) -> Option<i64> {
        if self.open.contains(&sock) || !self.closed.insert(sock) {
            return None;
        }
        self.order.push_back(sock);
        while self.order.len() > CLOSED_TOMBSTONES {
            let oldest = self.order.pop_front()?;
            if self.closed.remove(&oldest) {
                return Some(oldest);
            }
        }
        None
    }

    fn contains(&self, sock: i64) -> bool {
        self.open.contains(&sock) || self.closed.contains(&sock)
    }

    fn remove(&mut self, sock: i64) -> bool {
        let closed = self.closed.remove(&sock);
        if closed {
            self.order.retain(|held| *held != sock);
        }
        self.open.remove(&sock) || closed
    }

    fn len(&self) -> usize {
        self.open.len() + self.closed.len()
    }
}

#[derive(Clone, Copy)]
struct Park {
    sock: i64,
    side: Side,
    /// The plain socket's hold the parked operation is, `None` for a TLS operation.
    plain: Option<u64>,
}

/// Whose operations in flight end when an owner ends (EXEC-HTTP-7).
pub(crate) enum HolderEnd<'a> {
    /// A client session ended: every owner in it.
    Session(&'a str),
    /// A keyed row was dropped: the trait's row in the session that dropped it.
    Row { session: Option<&'a str>, trait_name: &'a str, row: &'a str },
    /// The kernel itself ended: every operation.
    All,
}

impl HolderEnd<'_> {
    fn ends(&self, owner: Option<&OwnerLabel>) -> bool {
        match (self, owner) {
            (HolderEnd::All, _) => true,
            (_, None) => false,
            (HolderEnd::Session(session), Some(owner)) => owner.session.as_deref() == Some(*session),
            (HolderEnd::Row { session, trait_name, row }, Some(owner)) => {
                let row = if *row == crate::process_result::RUNTIME_SINGLETON { "" } else { *row };
                owner.session.as_deref() == *session && owner.trait_name == *trait_name && owner.row == row
            }
        }
    }
}

impl TlsSockets {
    pub(crate) fn open_count(&self) -> usize {
        self.conns.lock().len()
    }

    pub(crate) fn pending_count(&self) -> usize {
        self.parks.lock().len()
    }

    /// The operations in flight on every TLS socket, parked or driven by a dispatch.
    pub(crate) fn parks_count(&self) -> usize {
        let conns: Vec<Arc<Conn>> = self.conns.lock().values().cloned().collect();
        conns.iter().map(|conn| conn.in_flight()).sum()
    }

    /// The operations in flight on plain sockets.
    pub(crate) fn plain_hold_count(&self) -> usize {
        self.plain.lock().count()
    }

    pub(crate) fn tombstone_count(&self) -> usize {
        self.tombstones.lock().len()
    }

    /// The host the kernel asks to close a raw socket when no step carries the ask.
    pub(crate) fn set_host(&self, host: Arc<dyn SessionPending>) {
        self.host.set(Some(host));
    }

    fn conn(&self, sock: i64) -> Option<Arc<Conn>> {
        self.conns.lock().get(&sock).cloned()
    }

    fn contains(&self, sock: i64) -> bool {
        self.conns.lock().contains_key(&sock)
    }

    /// `sock`'s new session: a connection the host opened under this id replaces any earlier one.
    fn open(&self, conn: Conn) {
        let sock = conn.sock();
        self.tombstones.lock().remove(sock);
        self.conns.lock().insert(sock, Arc::new(conn));
    }

    /// Drop `conn` from the table once its session ended; a failed one leaves a tombstone.
    fn settle(&self, conn: &Arc<Conn>) {
        let Some(ended) = conn.ended() else { return };
        self.unlist(conn);
        if ended == Ended::Failed {
            self.tombstone(conn.sock(), conn.raw_closed());
        }
    }

    fn unlist(&self, conn: &Arc<Conn>) {
        let sock = conn.sock();
        let mut conns = self.conns.lock();
        if conns.get(&sock).is_some_and(|held| Arc::ptr_eq(held, conn)) {
            conns.remove(&sock);
        }
    }

    fn tombstone(&self, sock: i64, confirmed: bool) {
        let dropped = {
            let mut tombstones = self.tombstones.lock();
            if confirmed {
                tombstones.insert_closed(sock)
            } else {
                tombstones.insert(sock);
                None
            }
        };
        if let Some(dropped) = dropped {
            self.drop_parks_of(dropped);
        }
    }

    /// A session the kernel ends outside its program's close (its dispatch dropped, its key cancelled, its holder
    /// ended): the host is asked to close the raw socket, and the id is tombstoned.
    fn end_conn(&self, conn: &Arc<Conn>) {
        self.unlist(conn);
        let confirmed = self.close_raw(conn.sock());
        conn.note_raw_closed(confirmed);
        self.tombstone(conn.sock(), confirmed);
    }

    /// Ask the host to close `sock`'s raw socket outside any step: `true` once it confirms the socket closed.
    fn close_raw(&self, sock: i64) -> bool {
        let host = self.host.get();
        match host.and_then(|host| host.close_socket(sock)) {
            Some(Ok(())) => true,
            Some(Err(error)) if error.kind == OsErrorKind::Closed => true,
            Some(Err(error)) => {
                tracing::warn!(sock, error = %error.message, "the host could not close a socket the kernel ended; its id stays tombstoned");
                false
            }
            None => false,
        }
    }

    /// End every operation in flight an owner `end` names holds, and close its socket: a TLS session ends and its id is
    /// tombstoned; a plain socket's raw socket is closed (tombstoned only when the host could not confirm the close).
    /// `unpark`: the host drops the ended owner's keyed asks itself (a session's), so their parks go now; otherwise each
    /// parked operation's completion, which the close brings, answers `closed`.
    pub(crate) fn end_holders(&self, end: &HolderEnd<'_>, unpark: bool) {
        let ends = |owner: Option<&OwnerLabel>| end.ends(owner);
        let conns: Vec<Arc<Conn>> = self.conns.lock().values().cloned().collect();
        for conn in conns {
            let Some(keys) = conn.end_holder(&ends) else { continue };
            tracing::warn!(sock = conn.sock(), "an owner ended with an operation in flight on a TLS socket: the kernel closes it");
            self.end_conn(&conn);
            if unpark {
                keys.iter().for_each(|key| self.unpark(key));
            }
        }
        let ended = self.plain.lock().end_holders(&ends);
        for (sock, keys) in ended {
            tracing::warn!(sock, "an owner ended with an operation in flight on a socket: the kernel closes it");
            if !self.close_raw(sock) {
                self.tombstones.lock().insert(sock);
            }
            if unpark {
                keys.iter().for_each(|key| self.unpark(key));
            }
        }
    }

    /// The program answered `os/tcp-connect` with `sock`.
    pub(crate) fn note_opened(&self, sock: i64) {
        self.opened.lock().insert(sock);
    }

    /// The program closed `sock` (whatever the answer): the id is no longer its own to end.
    pub(crate) fn note_closed(&self, sock: i64) {
        self.opened.lock().remove(&sock);
        self.listeners.lock().retain(|_, listener| *listener != sock);
    }

    /// The program's `os/tcp-listen` under host `key` answered with listener socket `sock`.
    pub(crate) fn note_listener(&self, key: &str, sock: i64) {
        self.note_opened(sock);
        self.listeners.lock().insert(key.to_string(), sock);
    }

    /// A message of the stream under host `key` reached the program: a connection a listening stream accepted is a socket
    /// the program owns from here.
    pub(crate) fn note_stream_message(&self, key: &str, outcome: &Result<Value, OsError>) {
        if !self.listeners.lock().contains_key(key) {
            return;
        }
        if let Ok(Value::Object(fields)) = outcome {
            if let Some(sock) = sock_id(fields.get("sock")) {
                self.note_opened(sock);
            }
        }
    }

    /// The ids of the sockets the program holds open.
    #[cfg(test)]
    pub(crate) fn opened_count(&self) -> usize {
        self.opened.lock().len()
    }

    /// The program ended (EXEC-CONC-7): every operation in flight ends, and every socket it opened and still holds,
    /// TLS or plain, is closed through `host`, the kernel that ran the close asking its host.
    pub(crate) fn end_program(&self, host: Option<Arc<dyn SessionPending>>) {
        // A hosted guest's ids are its own host's: the opener's host only stands in for a table that has none.
        self.host.set_if_empty(host);
        self.end_holders(&HolderEnd::All, true);
        // An idle TLS session has no holder to end: it ends with the program too, raw socket and all.
        let idle: Vec<Arc<Conn>> = self.conns.lock().values().cloned().collect();
        for conn in idle {
            self.opened.lock().remove(&conn.sock());
            self.end_conn(&conn);
        }
        self.listeners.lock().clear();
        let left: Vec<i64> = std::mem::take(&mut *self.opened.lock()).into_iter().collect();
        for sock in left {
            tracing::warn!(sock, "a program ended holding a socket it opened: the kernel closes it");
            self.close_raw(sock);
        }
    }

    /// The host this kernel closes raw sockets through.
    pub(crate) fn host_handle(&self) -> Option<Arc<dyn SessionPending>> {
        self.host.get()
    }

    /// A client session ended: the host drops its keyed asks, so the parks of its ended operations go too.
    pub(crate) fn end_session(&self, session: &str) {
        self.end_holders(&HolderEnd::Session(session), true);
    }

    /// The program cancelled the keyed ask parked under `key`: a plain socket's hold ends; a TLS session whose raw ask
    /// the host dropped no longer matches the wire, so it ends as a dropped dispatch's does.
    fn cancelled(&self, key: &str) {
        let Some(Park { sock, side, plain }) = self.parked(key) else { return };
        match plain {
            Some(hold) => {
                self.unpark(key);
                self.plain.lock().end(sock, hold);
            }
            None => {
                if let Some(conn) = self.conn(sock) {
                    if conn.abandon(side) {
                        self.end_conn(&conn);
                    }
                }
            }
        }
    }

    fn park(&self, key: &str, sock: i64, side: Side) {
        self.parks.lock().insert(key.to_string(), Park { sock, side, plain: None });
    }

    fn park_plain(&self, key: &str, sock: i64, hold: u64) {
        self.plain.lock().park(sock, hold);
        self.parks.lock().insert(key.to_string(), Park { sock, side: Side::Recv, plain: Some(hold) });
    }

    fn parked(&self, key: &str) -> Option<Park> {
        self.parks.lock().get(key).copied()
    }

    fn unpark(&self, key: &str) {
        self.parks.lock().remove(key);
    }

    fn drop_parks_of(&self, sock: i64) {
        self.parks.lock().retain(|_, park| park.sock != sock);
    }

    /// Whether an op on `sock` meets a tombstone; an `os/close` ends the tombstone, and the parks left on the id, and
    /// goes on to the host.
    fn tombstoned(&self, sock: i64, op: OsOp) -> bool {
        let mut tombstones = self.tombstones.lock();
        if op == OsOp::Close {
            if tombstones.remove(sock) {
                drop(tombstones);
                self.drop_parks_of(sock);
            }
            return false;
        }
        tombstones.contains(sock)
    }
}

impl Drop for TlsSockets {
    /// The kernel ended: every owner with an operation in flight ended with it.
    fn drop(&mut self) {
        self.end_holders(&HolderEnd::All, true);
    }
}

/// What the host is asked next to finish a parked TLS operation, or how the operation ended.
#[derive(Debug, Clone, PartialEq)]
pub enum TlsCompletion {
    Ask { op: OsOp, args: Vec<Value> },
    Done(Result<Value, OsError>),
}

struct TlsSpec {
    server_name: String,
    roots: RootCertStore,
    alpn: Vec<Vec<u8>>,
}

fn fail(op: OsOp, kind: OsErrorKind, what: impl std::fmt::Display) -> OsError {
    OsError::new(kind, format!("{}: {what}", op.name()))
}

fn sock_id(value: Option<&Value>) -> Option<i64> {
    value.and_then(Value::as_int)
}

fn parse_spec(op: OsOp, value: &Value, grants: &OsGrants) -> Result<TlsSpec, OsError> {
    let Value::Object(map) = value else {
        return Err(fail(
            op,
            OsErrorKind::Invalid,
            "the TLS argument must be { serverName, ca?, alpn? }",
        ));
    };
    if let Some(extra) = map
        .keys()
        .find(|k| !matches!(k.as_str(), "serverName" | "ca" | "alpn"))
    {
        return Err(fail(
            op,
            OsErrorKind::Invalid,
            format!("the TLS argument has no key `{extra}`"),
        ));
    }
    let Some(Value::String(name)) = map.get("serverName") else {
        return Err(fail(
            op,
            OsErrorKind::Invalid,
            "serverName must be a non-empty string",
        ));
    };
    let server_name = name.as_str().to_string();
    if server_name.is_empty() {
        return Err(fail(
            op,
            OsErrorKind::Invalid,
            "serverName must be a non-empty string",
        ));
    }
    if !grants.net_names_host(&server_name, NetKind::Tcp) {
        return Err(fail(
            op,
            OsErrorKind::Denied,
            format!("serverName {server_name} is not a host the net grant names"),
        ));
    }
    let roots = match map.get("ca") {
        None | Some(Value::Null) => web_roots(),
        Some(Value::String(pem)) => {
            roots_from_pem(pem.as_str()).map_err(|e| fail(op, OsErrorKind::Invalid, e))?
        }
        Some(_) => return Err(fail(op, OsErrorKind::Invalid, "ca must be PEM text")),
    };
    let alpn = match map.get("alpn") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(names)) => names
            .view()
            .iter()
            .map(|name| match name.as_ref() {
                Value::String(text) if !text.as_str().is_empty() => {
                    Ok(text.as_str().as_bytes().to_vec())
                }
                _ => Err(fail(
                    op,
                    OsErrorKind::Invalid,
                    "alpn must list non-empty protocol names",
                )),
            })
            .collect::<Result<_, _>>()?,
        Some(_) => {
            return Err(fail(
                op,
                OsErrorKind::Invalid,
                "alpn must list protocol names",
            ))
        }
    };
    Ok(TlsSpec {
        server_name,
        roots,
        alpn,
    })
}

struct Handshaken {
    sock: Value,
    stream: TlsStream,
}

/// The handshake as a [`Driver`]: an optional raw connect, then the TLS stream's own asks.
struct HandshakeRun {
    op: OsOp,
    connect: Option<Vec<Value>>,
    spec: Option<TlsSpec>,
    stream: Option<TlsStream>,
    outcome: Option<Result<Handshaken, OsError>>,
}

impl HandshakeRun {
    fn first(&mut self, sock: Option<Value>) -> DriverStep {
        match (&self.connect, sock) {
            (Some(args), None) => DriverStep::Ask(DriverAsk::Os {
                op: OsOp::TcpConnect,
                args: args.clone(),
                key: None,
            }),
            (_, Some(sock)) => self.begin(sock),
            (None, None) => self.end(Err(fail(
                self.op,
                OsErrorKind::Invalid,
                "no socket to upgrade",
            ))),
        }
    }

    fn begin(&mut self, sock: Value) -> DriverStep {
        let Some(spec) = self.spec.take() else {
            return self.end(Err(fail(
                self.op,
                OsErrorKind::Invalid,
                "the handshake began twice",
            )));
        };
        let (stream, event) = TlsStream::upgrade_with(
            &spec.server_name,
            sock,
            spec.roots.clone(),
            spec.alpn.clone(),
        );
        self.spec = Some(spec);
        self.stream = Some(stream);
        self.event(event)
    }

    fn event(&mut self, event: TlsEvent) -> DriverStep {
        match event {
            TlsEvent::Ask(ask) => DriverStep::Ask(ask),
            TlsEvent::Connected => {
                let Some(stream) = self.stream.take() else {
                    return self.end(Err(fail(
                        self.op,
                        OsErrorKind::Tls,
                        "the handshake ended with no session",
                    )));
                };
                let sock = stream.sock().clone();
                self.end(Ok(Handshaken { sock, stream }))
            }
            TlsEvent::Failed(message) => {
                let error = self
                    .stream
                    .as_ref()
                    .and_then(|stream| stream.host_error().cloned())
                    .unwrap_or_else(|| OsError::new(OsErrorKind::Tls, message));
                self.end(Err(error))
            }
            other => self.end(Err(fail(
                self.op,
                OsErrorKind::Tls,
                format!("unexpected {other:?} during the handshake"),
            ))),
        }
    }

    fn end(&mut self, outcome: Result<Handshaken, OsError>) -> DriverStep {
        self.outcome = Some(outcome);
        DriverStep::Done(Ok(Value::Null))
    }
}

impl Driver for HandshakeRun {
    fn resume(&mut self, answer: DriverAnswer) -> DriverStep {
        if self.stream.is_none() {
            return match answer {
                DriverAnswer::Os(Ok(Value::Object(fields))) => match fields.get("sock") {
                    Some(sock) => self.begin(sock.clone()),
                    None => self.end(Err(fail(
                        self.op,
                        OsErrorKind::Io,
                        "os/tcp-connect did not answer a socket",
                    ))),
                },
                DriverAnswer::Os(Ok(_)) => self.end(Err(fail(
                    self.op,
                    OsErrorKind::Io,
                    "os/tcp-connect did not answer a socket",
                ))),
                DriverAnswer::Os(Err(error)) => self.end(Err(error)),
                _ => self.end(Err(fail(
                    self.op,
                    OsErrorKind::Io,
                    "unexpected answer to os/tcp-connect",
                ))),
            };
        }
        let Some(stream) = self.stream.as_mut() else {
            return self.end(Err(fail(
                self.op,
                OsErrorKind::Tls,
                "the handshake has no stream",
            )));
        };
        let event = stream.resume(answer);
        self.event(event)
    }
}

fn traffic_of(op: OsOp, args: &[Value]) -> Result<(Traffic, Vec<u8>), OsError> {
    Ok(match op {
        OsOp::Send => match args.get(1) {
            Some(data @ (Value::String(_) | Value::Bytes(_))) => {
                let plain = data
                    .bytes_view()
                    .map_err(|e| fail(op, OsErrorKind::Invalid, format!("argument 2 is not bytes: {e}")))?
                    .into_owned();
                (Traffic::Send { plain: plain.len() }, plain)
            }
            _ => {
                return Err(fail(
                    op,
                    OsErrorKind::Invalid,
                    "argument 2 must be bytes",
                ))
            }
        },
        OsOp::Recv => match args.get(1).and_then(Value::as_int).and_then(|n| usize::try_from(n).ok()) {
            Some(count) => (Traffic::Recv { count }, Vec::new()),
            _ => {
                return Err(fail(
                    op,
                    OsErrorKind::Invalid,
                    "the count must be a non-negative integer",
                ))
            }
        },
        _ => (Traffic::Close, Vec::new()),
    })
}

/// A socket call on its way through the socket's connection actor: the call as the program made it, the owner whose
/// step made it, and where the call stands. Its raw asks are the asking dispatch's.
pub(crate) struct SocketLeg {
    sockets: Arc<TlsSockets>,
    request: IoRequest,
    owner: Option<OwnerLabel>,
    stage: Stage,
    answer: Option<IoAnswer>,
}

type Held = Vec<((String, Option<String>), Result<Option<String>, String>)>;

enum Stage {
    Start,
    /// The credential the send's segments name, asked of the host; the ones already answered.
    Credentials { asked: (String, Option<String>), held: Held },
    Handshake(Box<HandshakeRun>),
    /// The raw ask the actor made for this call's operation on `side`; `keyed` while it is the first one, which
    /// carries the call's key so the host may defer it.
    Traffic { conn: Arc<Conn>, side: Side, raw: OsOp, keyed: bool },
    /// A plain socket's operation, asked of the host as the program made it, under the owner's hold.
    Plain { sock: i64, hold: u64, keyed: bool },
    Ended,
}

/// The os ask a socket leg carries.
#[derive(Clone, Copy)]
struct OsAsk<'a> {
    op: OsOp,
    args: &'a [Value],
    key: Option<&'a str>,
    site: Option<&'a CallSite>,
    principal: Option<&'a str>,
    orbital: Option<&'a str>,
}

/// How a socket leg goes on: a raw ask the dispatch makes of the host, or the call's answer to journal.
pub(crate) enum LegStep {
    Ask(Box<SocketLeg>, IoRequest),
    Done(Exchange),
}

/// `Continue`: the next raw ask and the stage that reads its answer. `Break`: the call's answer.
type Next = ControlFlow<IoAnswer, (Stage, IoRequest)>;

impl SocketLeg {
    /// The host's answer to the leg's raw ask.
    pub(crate) fn take_answer(&mut self, answer: Option<IoAnswer>) {
        self.answer = answer;
    }

    fn parts(request: &IoRequest) -> Result<OsAsk<'_>, OsError> {
        match request {
            IoRequest::Os { op, args, key, site, principal, orbital } => Ok(OsAsk {
                op: *op,
                args: args.as_slice(),
                key: key.as_deref(),
                site: site.as_ref(),
                principal: principal.as_deref(),
                orbital: orbital.as_deref(),
            }),
            other => Err(OsError::new(OsErrorKind::Invalid, format!("a socket call carries an os ask, not {other:?}"))),
        }
    }
}

impl Drop for SocketLeg {
    /// A leg dropped with its raw ask out (its dispatch was abandoned) leaves a session that no longer matches the wire;
    /// a plain socket's hold just ends.
    fn drop(&mut self) {
        match &self.stage {
            Stage::Traffic { conn, side, .. } => {
                if conn.abandon(*side) {
                    self.sockets.end_conn(conn);
                }
            }
            Stage::Plain { sock, hold, .. } => self.sockets.plain.lock().end(*sock, *hold),
            _ => {}
        }
    }
}

fn os_answer(outcome: Result<Value, OsError>) -> IoAnswer {
    IoAnswer::Os(outcome.map(Secret::new))
}

fn driver_answer(answer: Option<IoAnswer>) -> DriverAnswer {
    match answer {
        Some(IoAnswer::Os(out)) => DriverAnswer::Os(out.map(Secret::into_inner)),
        Some(IoAnswer::Random(out)) => DriverAnswer::Random(out),
        Some(IoAnswer::Clock(out)) => DriverAnswer::Clock(out),
        other => DriverAnswer::Os(Err(OsError::new(OsErrorKind::Io, format!("unexpected host answer {other:?}")))),
    }
}

impl RuntimeKernel {

    fn handshake_of(&self, op: OsOp, args: &[Value], orbital: Option<&str>) -> Result<HandshakeRun, OsError> {
        let (connect, spec) = match op {
            OsOp::TlsUpgrade => {
                if sock_id(args.first()).is_none() {
                    return Err(fail(op, OsErrorKind::Invalid, "the socket must be an open handle"));
                }
                let spec = args
                    .get(1)
                    .ok_or_else(|| fail(op, OsErrorKind::Invalid, "the TLS argument is missing"))?;
                (None, spec)
            }
            _ => {
                let (Some(connect), Some(spec)) = (args.get(..2), args.get(2)) else {
                    return Err(fail(op, OsErrorKind::Invalid, "the TLS argument is missing"));
                };
                (Some(connect.to_vec()), spec)
            }
        };
        let (grants, _) = self.program().os_grants.for_orbital(orbital).resolve_anchors(&self.grants.os_anchors.read());
        let spec = parse_spec(op, spec, &grants)?;
        Ok(HandshakeRun { op, connect, spec: Some(spec), stream: None, outcome: None })
    }

    /// The socket leg for the step's one pending request, when it is a socket call.
    pub(crate) fn socket_leg(&self, pending: &mut crate::resumable::Asks, call: Option<SocketCall>) -> Option<SocketLeg> {
        let call = call?;
        if pending.len() != 1 {
            return None;
        }
        let request = pending.pop()?;
        Some(SocketLeg { sockets: self.tls.clone(), request, owner: call.owner, stage: Stage::Start, answer: None })
    }

    /// Drive `leg` until it needs the host or has the call's answer.
    pub(crate) fn drive_socket_leg(&self, mut leg: Box<SocketLeg>) -> LegStep {
        let ask = match SocketLeg::parts(&leg.request) {
            Ok(ask) => ask,
            Err(error) => return LegStep::Done(Exchange::new(leg.request.clone(), os_answer(Err(error)))),
        };
        let stage = std::mem::replace(&mut leg.stage, Stage::Ended);
        let answer = leg.answer.take();
        let next = match stage {
            Stage::Start => self.leg_start(&leg, ask),
            Stage::Credentials { asked, mut held } => {
                let value = match answer {
                    Some(IoAnswer::Secret(out)) => out.map(|value| value.map(Secret::into_inner)),
                    other => Err(format!("unexpected answer to a credential ask: {other:?}")),
                };
                held.push((asked, value));
                self.leg_traffic(&leg, ask, held)
            }
            Stage::Handshake(mut run) => {
                let step = run.resume(driver_answer(answer));
                self.leg_handshake(ask, run, step)
            }
            Stage::Traffic { conn, side, raw, keyed } => match answer {
                Some(IoAnswer::ServiceDeferred) if keyed => {
                    if let Some(key) = ask.key {
                        self.tls.park(key, conn.sock(), side);
                        conn.mark_parked(side);
                    }
                    Next::Break(IoAnswer::ServiceDeferred)
                }
                Some(IoAnswer::Os(out)) => {
                    let outcome = out
                        .map(Secret::into_inner)
                        .and_then(|answer| orbital_core_base::os::answer_with_declared_bytes(raw, answer));
                    let step = conn.answer(side, outcome);
                    self.leg_conn_step(ask, conn, side, step, false)
                }
                other => {
                    let step = conn.answer(side, Err(fail(raw, OsErrorKind::Io, format!("the host answered {other:?}"))));
                    self.leg_conn_step(ask, conn, side, step, false)
                }
            },
            Stage::Plain { sock, hold, keyed } => match answer {
                Some(IoAnswer::ServiceDeferred) if keyed => {
                    match ask.key {
                        Some(key) => self.tls.park_plain(key, sock, hold),
                        None => self.tls.plain.lock().end(sock, hold),
                    }
                    Next::Break(IoAnswer::ServiceDeferred)
                }
                Some(answer) => {
                    let closed = ask.op == OsOp::Close && matches!(&answer, IoAnswer::Os(Ok(_)));
                    let left = {
                        let mut plain = self.tls.plain.lock();
                        plain.end(sock, hold);
                        if closed { plain.end_socket(sock) } else { Vec::new() }
                    };
                    left.iter().for_each(|key| self.tls.unpark(key));
                    Next::Break(answer)
                }
                None => {
                    self.tls.plain.lock().end(sock, hold);
                    Next::Break(os_answer(Err(fail(ask.op, OsErrorKind::Io, "the host answered nothing"))))
                }
            },
            Stage::Ended => Next::Break(os_answer(Err(OsError::new(OsErrorKind::Io, "the socket call already ended")))),
        };
        match next {
            Next::Continue((stage, request)) => {
                leg.stage = stage;
                LegStep::Ask(leg, request)
            }
            Next::Break(answer) => {
                let request = leg.request.clone();
                LegStep::Done(Exchange::new(request, answer))
            }
        }
    }

    fn leg_start(&self, leg: &SocketLeg, ask: OsAsk<'_>) -> Next {
        let OsAsk { op, args, orbital, .. } = ask;
        match op {
            OsOp::TlsUpgrade | OsOp::TcpConnect => {
                let mut run = match self.handshake_of(op, args, orbital) {
                    Ok(run) => Box::new(run),
                    Err(error) => return Next::Break(os_answer(Err(error))),
                };
                let sock = match op {
                    OsOp::TlsUpgrade => {
                        let Some(id) = sock_id(args.first()) else {
                            return Next::Break(os_answer(Err(fail(op, OsErrorKind::Invalid, "the socket must be an open handle"))));
                        };
                        if self.tls.contains(id) {
                            return Next::Break(os_answer(Err(fail(op, OsErrorKind::Invalid, "the socket is already TLS"))));
                        }
                        let checked = self.tls.plain.lock().begin(id, op, leg.owner.as_ref(), None);
                        match checked {
                            Err(refused) => return Next::Break(os_answer(Err(refused))),
                            Ok(hold) => self.tls.plain.lock().end(id, hold),
                        }
                        Some(Value::Number(id as f64))
                    }
                    _ => None,
                };
                let step = run.first(sock);
                self.leg_handshake(ask, run, step)
            }
            _ => match sock_id(args.first()) {
                Some(sock) if self.tls.contains(sock) => self.leg_traffic(leg, ask, Vec::new()),
                Some(sock) if self.tls.tombstoned(sock, op) => Next::Break(os_answer(Err(fail(op, OsErrorKind::Closed, "not an open socket")))),
                sock => self.leg_plain(leg, ask, sock),
            },
        }
    }

    /// A plain socket's operation: held for the asking owner (another owner's operation in flight refuses it), then
    /// asked of the host exactly as the program made it, so its bytes, deferral and completion are the host's own.
    fn leg_plain(&self, leg: &SocketLeg, ask: OsAsk<'_>, sock: Option<i64>) -> Next {
        let OsAsk { op, key, site, .. } = ask;
        let Some(sock) = sock else {
            return Next::Break(os_answer(Err(fail(op, OsErrorKind::Invalid, "the socket must be an open handle"))));
        };
        match self.tls.plain.lock().begin(sock, op, leg.owner.as_ref(), key) {
            Err(refused) => Next::Break(os_answer(Err(refused))),
            Ok(hold) => Next::Continue((Stage::Plain { sock, hold, keyed: key.is_some() && site.is_some() }, leg.request.clone())),
        }
    }

    fn leg_handshake(&self, os_ask: OsAsk<'_>, mut run: Box<HandshakeRun>, mut step: DriverStep) -> Next {
        let orbital = os_ask.orbital;
        loop {
            let ask = match step {
                DriverStep::Done(_) => return self.leg_handshaken(os_ask.op, *run),
                DriverStep::Ask(ask) => ask,
            };
            let request = match ask {
                DriverAsk::Os { op, args, key } => IoRequest::Os {
                    op,
                    args,
                    key,
                    site: None,
                    principal: None,
                    orbital: orbital.map(str::to_string),
                },
                DriverAsk::Random { bytes } => IoRequest::Random { bytes },
                DriverAsk::Clock => match self.io.configured_now() {
                    Some(now) => {
                        step = run.resume(DriverAnswer::Clock(Ok(now)));
                        continue;
                    }
                    None => IoRequest::Clock,
                },
                other => {
                    step = run.resume(DriverAnswer::Os(Err(OsError::new(OsErrorKind::Io, format!("a handshake does not ask {other:?}")))));
                    continue;
                }
            };
            return Next::Continue((Stage::Handshake(run), request));
        }
    }

    fn leg_handshaken(&self, op: OsOp, run: HandshakeRun) -> Next {
        let outcome = run
            .outcome
            .unwrap_or_else(|| Err(fail(op, OsErrorKind::Tls, "the handshake ended with no outcome")));
        let Handshaken { sock, stream } = match outcome {
            Ok(done) => done,
            Err(error) => return Next::Break(os_answer(Err(error))),
        };
        let Some(id) = sock_id(Some(&sock)) else {
            return Next::Break(os_answer(Err(fail(op, OsErrorKind::Io, "the host answered a socket that is not a handle"))));
        };
        let negotiated = stream
            .alpn_protocol()
            .map(|name| String::from_utf8_lossy(&name).into_owned());
        let Some((client, inbox, eof_seen)) = stream.into_session() else {
            return Next::Break(os_answer(Err(fail(op, OsErrorKind::Tls, "the handshake ended with no session"))));
        };
        self.tls.open(Conn::new(id, client, inbox, eof_seen));
        let mut answer = ValueMap::from_iter([("sock".into(), sock)]);
        if let Some(name) = negotiated {
            answer.insert("alpn".into(), Value::string(name));
        }
        Next::Break(os_answer(Ok(Value::object(answer))))
    }

    /// The send's credential segments are filled in here, each credential asked of the host by name as one of the
    /// leg's raw asks, so the journal holds only the call as the program made it and the host sees only ciphertext.
    fn leg_traffic(&self, leg: &SocketLeg, ask: OsAsk<'_>, held: Held) -> Next {
        let OsAsk { op, args, key, principal, .. } = ask;
        let missing = std::cell::RefCell::new(None);
        let source = |name: &str, who: Option<&str>| -> Result<Option<String>, String> {
            if let Some((_, value)) = held.iter().find(|((n, w), _)| n == name && w.as_deref() == who) {
                return value.clone();
            }
            *missing.borrow_mut() = Some((name.to_string(), who.map(str::to_string)));
            Err(AWAITING_HOST.to_string())
        };
        let resolved = orbital_core_base::os::resolve_credential_segments(op, args, principal, Some(&source));
        if let Some((name, who)) = missing.into_inner() {
            let request = IoRequest::Secret { name: name.clone(), principal: who.clone() };
            return Next::Continue((Stage::Credentials { asked: (name, who), held }, request));
        }
        let resolved = match resolved {
            Ok(resolved) => resolved,
            Err(error) => return Next::Break(os_answer(Err(error))),
        };
        let (traffic, plain) = match traffic_of(op, &resolved) {
            Ok(traffic) => traffic,
            Err(error) => return Next::Break(os_answer(Err(error))),
        };
        let Some(conn) = sock_id(args.first()).and_then(|sock| self.tls.conn(sock)) else {
            return Next::Break(os_answer(Err(fail(op, OsErrorKind::Closed, "not an open socket"))));
        };
        let step = conn.begin(traffic, &plain, leg.owner.as_ref(), key);
        self.leg_conn_step(ask, conn, traffic.side(), step, true)
    }

    fn leg_conn_step(&self, ask: OsAsk<'_>, conn: Arc<Conn>, side: Side, step: ConnStep, first: bool) -> Next {
        match step {
            ConnStep::Done(outcome) => {
                self.tls.settle(&conn);
                Next::Break(os_answer(outcome))
            }
            ConnStep::Ask { op, args } => {
                let OsAsk { key, site, .. } = ask;
                let keyed = first && matches!(op, OsOp::Send | OsOp::Recv) && key.is_some() && site.is_some();
                let request = IoRequest::Os {
                    op,
                    args,
                    key: if keyed { key.map(str::to_string) } else { None },
                    site: if keyed { site.cloned() } else { None },
                    principal: None,
                    orbital: None,
                };
                Next::Continue((Stage::Traffic { conn, side, raw: op, keyed }, request))
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn tls_open_op_error(&self, sock: i64, send: bool) -> Option<OsErrorKind> {
        let traffic = if send { Traffic::Send { plain: 0 } } else { Traffic::Recv { count: 1 } };
        match self.tls.conn(sock) {
            Some(conn) => conn.refusal(traffic, None).map(|error| error.kind),
            None => Some(OsErrorKind::Closed),
        }
    }

    /// Whether `key` names a keyed TLS operation parked on a deferred raw ask.
    pub fn tls_pending(&self, key: &str) -> bool {
        self.tls.parked(key).is_some()
    }

    /// Park `key` as a socket leg does once the host deferred its raw read, on a socket that is not open.
    #[cfg(test)]
    pub(crate) fn tls_park_for_test(&self, key: &str) {
        self.tls.park(key, -1, Side::Recv);
    }

    /// Feed the host's raw outcome of the ask that parked `key` into its TLS operation. `None` when `key` parks no
    /// TLS operation (the outcome is the program's as it stands); otherwise the next raw ask the host must answer
    /// (pass its outcome to this method again) or the program's outcome. The socket's connection actor holds the
    /// session, so operations that completed meanwhile are part of it.
    pub fn tls_complete(&self, key: &str, raw: Result<Value, OsError>) -> Option<TlsCompletion> {
        let Park { sock, side, plain } = self.tls.parked(key)?;
        if let Some(hold) = plain {
            self.tls.unpark(key);
            self.tls.plain.lock().end(sock, hold);
            return Some(TlsCompletion::Done(raw));
        }
        let Some(conn) = self.tls.conn(sock) else {
            self.tls.unpark(key);
            let op = if side == Side::Recv { OsOp::Recv } else { OsOp::Send };
            return Some(TlsCompletion::Done(Err(fail(op, OsErrorKind::Closed, "not an open socket"))));
        };
        match conn.answer(side, raw) {
            ConnStep::Ask { op, args } => Some(TlsCompletion::Ask { op, args }),
            ConnStep::Done(outcome) => {
                self.tls.unpark(key);
                self.tls.settle(&conn);
                Some(TlsCompletion::Done(outcome))
            }
        }
    }
}

impl crate::kernel::Turn<'_> {
    /// The program cancelled `keys` (program keys of this step's owner): a socket operation parked under one ends.
    pub(super) fn cancel_socket_ops(&self, keys: &[&str]) {
        let (session, scratch) = (self.naming_session(), self.scratch());
        for key in keys {
            self.kernel().tls.cancelled(&self.kernel().io.host_key_in(session.as_deref(), &scratch, key));
        }
    }

    /// The kernel's answer to an `os/` ask it owns or that rides a TLS socket; `None` when the host answers it.
    pub(super) fn tls_os(
        &self,
        op: OsOp,
        args: &[Value],
        key: Option<&str>,
        principal: Option<&str>,
        orbital: Option<&str>,
    ) -> Option<Result<Value, OsError>> {
        match op {
            OsOp::Fetch => self.kernel().fetch_refusal(op, args, orbital).map(Err),
            OsOp::TlsUpgrade => Some(self.tls_handshake(op, args, key, principal, orbital)),
            OsOp::TcpConnect if args.len() > 2 => Some(self.tls_handshake(op, args, key, principal, orbital)),
            OsOp::Send | OsOp::Recv | OsOp::Close => {
                let sock = sock_id(args.first())?;
                if self.step_io().in_step() || self.kernel().tls.contains(sock) {
                    return Some(self.socket_call(op, args, key, principal, orbital));
                }
                if self.kernel().tls.tombstoned(sock, op) {
                    return Some(Err(fail(op, OsErrorKind::Closed, "not an open socket")));
                }
                None
            }
            _ => None,
        }
    }

    /// The handshake's arguments are checked here, before any raw ask; the handshake itself is a socket call.
    fn tls_handshake(
        &self,
        op: OsOp,
        args: &[Value],
        key: Option<&str>,
        principal: Option<&str>,
        orbital: Option<&str>,
    ) -> Result<Value, OsError> {
        self.kernel().handshake_of(op, args, orbital)?;
        self.socket_call(op, args, key, principal, orbital)
    }

    fn socket_call(
        &self,
        op: OsOp,
        args: &[Value],
        key: Option<&str>,
        principal: Option<&str>,
        orbital: Option<&str>,
    ) -> Result<Value, OsError> {
        let io = self.step_io();
        if !io.in_step() {
            if matches!(*self.scratch().answerer.lock(), Some(crate::resumable::NowCall::Kernel(_))) {
                return Err(OsError::no_os_host(op));
            }
            return Err(fail(op, OsErrorKind::Unsupported, "a TLS socket is the kernel's, reached only from a resumable dispatch"));
        }
        io.socket_os(op, args, key, principal, orbital, io.step_owner_in(self.thread_session().as_deref(), &self.scratch()))
    }

    /// The sockets this kernel's program opened, for the close that ends the program (EXEC-CONC-7).
    pub(super) fn note_socket_ownership(&self, op: OsOp, args: &[Value], key: Option<&str>, outcome: &Result<Value, OsError>) {
        match op {
            OsOp::TcpListen => {
                if let (Ok(Value::Object(fields)), Some(key)) = (outcome, key) {
                    if let Some(sock) = sock_id(fields.get("sock")) {
                        self.kernel().tls.note_listener(key, sock);
                    }
                }
            }
            OsOp::TcpConnect => {
                if let Ok(Value::Object(fields)) = outcome {
                    if let Some(sock) = sock_id(fields.get("sock")) {
                        self.kernel().tls.note_opened(sock);
                    }
                }
            }
            OsOp::Close => {
                if let Some(sock) = sock_id(args.first()) {
                    self.kernel().tls.note_closed(sock);
                }
            }
            _ => {}
        }
    }

    /// A keyed row dropped (EXEC-HTTP-7): an operation in flight its row holds on a socket closes that socket.
    pub(super) fn end_socket_holder_row(&self, trait_name: &str, row: &str) {
        let session = self.thread_session();
        self.kernel().tls.end_holders(&HolderEnd::Row { session: session.as_deref(), trait_name, row }, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core_base::json_value::from_json_value;
    use crate::effects::response::{EventRequest, EventResponse};
    use crate::embed::{EmbeddedServer, ServerProgress};
    use crate::resumable::{IoAnswer, IoReply, IoRequest};
    use crate::tls::stream::tests::{FakeServer, CERT, NOW};
    use serde_json::{json, Value as Json};

    #[test]
    fn parts_refuses_a_request_that_is_not_an_os_ask() {
        let refused = SocketLeg::parts(&IoRequest::Clock).map(|ask| ask.op).expect_err("a clock ask is no close");
        assert_eq!(refused.kind, OsErrorKind::Invalid);
    }

    #[test]
    fn control_parts_reads_an_os_ask() {
        let request = IoRequest::Os {
            op: OsOp::Recv,
            args: vec![Value::Number(5.0)],
            key: Some("k".to_string()),
            site: None,
            principal: None,
            orbital: Some("Main".to_string()),
        };
        let ask = SocketLeg::parts(&request).expect("an os ask");
        assert_eq!((ask.op, ask.args.len(), ask.key, ask.principal, ask.orbital), (OsOp::Recv, 1, Some("k"), None, Some("Main")));
        assert!(ask.site.is_none());
    }

    #[test]
    fn handshake_of_refuses_a_short_argument_list() {
        let server = EmbeddedServer::new(schema_chain(vec![], grants(), vec![])).expect("server");
        let args = [Value::string("localhost".to_string()), Value::Number(443.0)];
        for given in 0..=args.len() {
            let refused = server.kernel().handshake_of(OsOp::TcpConnect, &args[..given], Some("Main")).err();
            assert_eq!(refused.map(|error| error.kind), Some(OsErrorKind::Invalid), "{given} arguments");
        }
    }

    #[test]
    fn control_handshake_of_reads_a_well_formed_argument_list() {
        let server = EmbeddedServer::new(schema_chain(vec![], grants(), vec![])).expect("server");
        let args = [
            Value::string("localhost".to_string()),
            Value::Number(443.0),
            Value::record([("serverName", Value::string("localhost".to_string()))]),
        ];
        let run = server.kernel().handshake_of(OsOp::TcpConnect, &args, Some("Main")).expect("well formed");
        assert_eq!(run.connect, Some(args[..2].to_vec()));
    }

    #[test]
    fn a_tombstone_answers_closed_until_the_program_closes_the_socket() {
        let sockets = TlsSockets::default();
        sockets.tombstones.lock().insert(7);
        assert!(!sockets.contains(7));
        assert!(sockets.tombstoned(7, OsOp::Send), "a send meets the tombstone");
        assert!(sockets.tombstoned(7, OsOp::Recv), "a receive meets the tombstone");
        assert_eq!(sockets.tombstone_count(), 1);
        assert!(!sockets.tombstoned(7, OsOp::Close), "the program's close goes on to the host");
        assert_eq!(sockets.tombstone_count(), 0, "and ends the tombstone");
        assert!(!sockets.tombstoned(7, OsOp::Send));
        assert!(!sockets.tombstoned(8, OsOp::Send), "control: a socket that never had a session has none");
    }

    fn pem() -> String {
        let body = codec::base64_encode(CERT);
        let lines: Vec<&str> = body
            .as_bytes()
            .chunks(64)
            .map(|c| std::str::from_utf8(c).expect("ascii"))
            .collect();
        format!(
            "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
            lines.join("\n")
        )
    }

    fn routes(ok: &str) -> Json {
        json!({ "emit": { "success": ok, "failure": "BAD" } })
    }

    fn schema(go: Vec<Json>, grants: Json) -> orbital_core_base::schema::types::OrbitalSchema {
        schema_recv(go, grants, json!(["os/recv", 5, 4096, routes("GOT")]))
    }

    fn schema_recv(
        go: Vec<Json>,
        grants: Json,
        recv: Json,
    ) -> orbital_core_base::schema::types::OrbitalSchema {
        schema_chain(
            go,
            grants,
            vec![
                (
                    "CONNECTED",
                    vec![json!(["os/send", 5, "cGluZw==", routes("SENT")])],
                ),
                ("SENT", vec![recv]),
                ("GOT", vec![json!(["os/close", 5, routes("CLOSED")])]),
            ],
        )
    }

    /// The host key the `Host` trait's keyed ask carries from the singleton frame of the program session.
    fn host_key(key: &str) -> String {
        crate::resumable::host_call_key(None, "Host", "", key)
    }

    fn schema_chain(
        go: Vec<Json>,
        grants: Json,
        chain: Vec<(&str, Vec<Json>)>,
    ) -> orbital_core_base::schema::types::OrbitalSchema {
        let mut transitions =
            vec![json!({ "from": "idle", "to": "idle", "event": "GO", "effects": go })];
        for (event, effects) in chain {
            transitions
                .push(json!({ "from": "idle", "to": "idle", "event": event, "effects": effects }));
        }
        for event in ["CLOSED", "BAD"] {
            transitions.push(json!({ "from": "idle", "to": "idle", "event": event }));
        }
        from_json_value(&json!({
            "name": "App",
            "typeContractVersion": 1,
            "osGrants": grants,
            "orbitals": [{
                "name": "Main",
                "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Host", "linkedEntity": "Job",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": transitions } }]
            }]
        }))
        .expect("schema")
    }

    fn grants() -> Json {
        json!({ "net": [{ "target": "localhost:443", "kinds": ["tcp"] }] })
    }

    struct Wire {
        server: FakeServer,
        seed: u8,
        sent: Vec<Vec<u8>>,
        ops: Vec<OsOp>,
        defer_recv: bool,
        deferred: Vec<String>,
        secrets: Vec<(String, String)>,
        asked: Vec<String>,
        asked_for: Vec<Option<String>>,
        viewer: Option<Json>,
        /// The raw sockets closed, by the program or by the kernel through [`FakeHost`]: an op on one answers `closed`.
        closed: Arc<Mutex<HashSet<i64>>>,
        /// The socket is plain: its bytes never reach the fake TLS server, and a receive answers `pong`.
        plain: bool,
    }

    impl Wire {
        fn new(seed: u8) -> Self {
            Self {
                server: FakeServer::new(9),
                seed,
                sent: Vec::new(),
                ops: Vec::new(),
                defer_recv: false,
                deferred: Vec::new(),
                secrets: Vec::new(),
                asked: Vec::new(),
                asked_for: Vec::new(),
                viewer: None,
                closed: Arc::default(),
                plain: false,
            }
        }

        fn answer(&mut self, request: &IoRequest) -> IoAnswer {
            match request {
                IoRequest::Os {
                    op: OsOp::Recv,
                    key: Some(key),
                    site: Some(_),
                    ..
                } if self.defer_recv => {
                    self.deferred.push(key.clone());
                    IoAnswer::ServiceDeferred
                }
                IoRequest::Random { bytes } => {
                    IoAnswer::Random(Ok(vec![self.seed; *bytes as usize].into()))
                }
                IoRequest::Secret { name, principal } => {
                    self.asked.push(name.clone());
                    self.asked_for.push(principal.clone());
                    let held = |name: &String| match principal {
                        Some(who) => format!("{name}@{who}"),
                        None => name.clone(),
                    };
                    IoAnswer::Secret(Ok(self
                        .secrets
                        .iter()
                        .find(|(stored, _)| *stored == held(name))
                        .map(|(_, value)| Secret::new(value.clone()))))
                }
                IoRequest::Clock => IoAnswer::Clock(Ok((NOW * 1000) as i64)),
                IoRequest::Os {
                    op: OsOp::Recv,
                    key: Some(key),
                    site: Some(_),
                    ..
                } if self.defer_recv => {
                    self.deferred.push(key.clone());
                    IoAnswer::ServiceDeferred
                }
                IoRequest::Os { op, args, .. } => {
                    self.ops.push(*op);
                    IoAnswer::Os(self.os(*op, args).map(Into::into))
                }
                other => IoAnswer::Service(Err(format!("unexpected {other:?}"))),
            }
        }

        fn os(&mut self, op: OsOp, args: &[Value]) -> Result<Value, OsError> {
            match op {
                OsOp::TcpConnect => {
                    self.closed.lock().remove(&5);
                    Ok(Value::record([("sock", Value::Number(5.0))]))
                }
                OsOp::Send | OsOp::Recv if sock_id(args.first()).is_some_and(|sock| self.closed.lock().contains(&sock)) => {
                    Err(fail(op, OsErrorKind::Closed, "not an open socket"))
                }
                OsOp::Send => {
                    let bytes = args.get(1).expect("send data").bytes_view().expect("bytes").into_owned();
                    if !self.plain {
                        self.server.receive(&bytes);
                    }
                    self.sent.push(bytes.clone());
                    Ok(Value::record([("bytes", Value::Number(bytes.len() as f64))]))
                }
                OsOp::Recv => {
                    let bytes = if self.plain { b"pong".to_vec() } else { self.server.take(16384) };
                    Ok(Value::record([
                        ("data", Value::bytes(bytes.clone())),
                        ("eof", Value::Bool(bytes.is_empty())),
                    ]))
                }
                OsOp::Close => {
                    if let Some(sock) = sock_id(args.first()) {
                        self.closed.lock().insert(sock);
                    }
                    Ok(Value::record([]))
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    fn run(server: &EmbeddedServer, wire: &mut Wire) -> EventResponse {
        run_event(server, wire, "GO")
    }

    fn run_event(server: &EmbeddedServer, wire: &mut Wire, event: &str) -> EventResponse {
        run_on(server, wire, "Host", event)
    }

    fn run_on(server: &EmbeddedServer, wire: &mut Wire, trait_name: &str, event: &str) -> EventResponse {
        run_intercepting(server, wire, trait_name, event, &mut |_| None)
    }

    /// Run `event` on `trait_name`, answering a request `intercept` answers its way and every other as the wire does.
    fn run_intercepting(
        server: &EmbeddedServer,
        wire: &mut Wire,
        trait_name: &str,
        event: &str,
        intercept: &mut dyn FnMut(&IoRequest) -> Option<IoAnswer>,
    ) -> EventResponse {
        let request = EventRequest {
            event: event.to_string(),
            target_trait: Some(trait_name.to_string()),
            client_id: wire.viewer.as_ref().and_then(|user| user["id"].as_str().map(str::to_string)),
            ..Default::default()
        };
        if let Some(client) = request.client_id.clone() {
            let mount = EventRequest { client_id: Some(client), mount: Some(Vec::new()), ..Default::default() };
            server.start("Main", mount).expect("an empty mount sets the viewer's session up");
        }
        let mut progress = server.start("Main", request).expect("start");
        loop {
            match progress {
                ServerProgress::Done(response) => return response,
                ServerProgress::Await { flight, requests } => {
                    let replies = requests
                        .into_iter()
                        .map(|pending| IoReply {
                            id: pending.id,
                            answer: match &pending.request {
                                IoRequest::ReadRow { .. } => {
                                    IoAnswer::Row(Err("no row".to_string()))
                                }
                                other => intercept(other).unwrap_or_else(|| wire.answer(other)),
                            },
                        })
                        .collect();
                    progress = server.resume(flight, replies).expect("resume");
                }
                ServerProgress::Queued { ticket } => panic!("queued {ticket}"),
            }
        }
    }

    fn payload(response: &EventResponse, event: &str) -> Option<Json> {
        response
            .emitted_events
            .iter()
            .find(|e| e.event == event)
            .map(|e| serde_json::to_value(e.payload.as_ref()).expect("payload"))
    }

    fn answer_value(response: &EventResponse, event: &str) -> Option<Json> {
        payload(response, event).and_then(|p| p.get("value").cloned())
    }

    fn connect_tls(ca: bool, server_name: &str) -> Json {
        let mut tls = json!({ "serverName": server_name });
        if ca {
            tls["ca"] = json!(pem());
        }
        json!(["os/tcp-connect", "localhost", 443, tls, routes("CONNECTED")])
    }

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    #[test]
    fn a_tls_connect_send_recv_and_close_carry_plaintext_to_the_program_and_only_ciphertext_to_the_host(
    ) {
        let server = EmbeddedServer::new(schema(vec![connect_tls(true, "localhost")], grants()))
            .expect("server");
        let mut wire = Wire::new(7);
        let response = run(&server, &mut wire);
        assert_eq!(
            answer_value(&response, "SENT"),
            Some(json!({ "bytes": 4.0 })),
            "the program sees its plaintext length"
        );
        let got = answer_value(&response, "GOT").expect("received");
        assert_eq!(got["data"], json!(codec::base64_encode(b"pong")));
        assert!(payload(&response, "CLOSED").is_some());
        assert!(payload(&response, "BAD").is_none());
        assert!(
            wire.sent.iter().all(|raw| !contains(raw, b"ping")),
            "control: the host never sees the plaintext"
        );
        assert_eq!(
            wire.sent[0][0], 0x16,
            "the first raw bytes are a TLS handshake record"
        );
        assert_eq!(wire.ops.last(), Some(&OsOp::Close));
        assert!(!server.kernel().tls_pending("none"));
    }

    fn segment_schema(segments: Json) -> orbital_core_base::schema::types::OrbitalSchema {
        schema_chain(
            vec![connect_tls(true, "localhost")],
            grants(),
            vec![
                ("CONNECTED", vec![json!(["os/send", 5, segments, routes("SENT")])]),
                ("SENT", vec![json!(["os/close", 5, routes("CLOSED")])]),
            ],
        )
    }

    #[test]
    fn a_credential_segment_of_a_tls_send_reaches_the_peer_and_neither_the_host_nor_the_journal_sees_it() {
        let segments = json!([
            { "bytes": codec::base64_encode(b"AUTH "), "credential": "REDIS_PASSWORD" },
            { "bytes": codec::base64_encode(b"\r\n"), "credential": "" }
        ]);
        let server = EmbeddedServer::new(segment_schema(segments)).expect("server");
        let mut wire = Wire::new(7);
        wire.secrets.push(("REDIS_PASSWORD".to_string(), "hunter2-pass".to_string()));
        let response = run(&server, &mut wire);
        assert_eq!(answer_value(&response, "SENT"), Some(json!({ "bytes": 19.0 })), "the program sees the plaintext length, credential included");
        assert_eq!(wire.server.app_received(), b"AUTH hunter2-pass\r\n", "the peer decrypted the credential");
        assert_eq!(wire.asked, vec!["REDIS_PASSWORD".to_string()], "the kernel asked the credential by name");
        assert!(wire.sent.iter().all(|raw| !contains(raw, b"hunter2-pass")), "the host sees only ciphertext");
        let shown = format!("{response:?} {:?}", wire.asked);
        assert!(!shown.contains("hunter2-pass"), "the response never shows the credential: {shown}");
        assert!(payload(&response, "BAD").is_none());
    }

    #[test]
    fn a_user_segment_of_a_tls_send_asks_the_dispatchs_viewer_and_without_one_sends_nothing() {
        let segments = json!([
            { "bytes": codec::base64_encode(b"AUTH "), "credential": "TOKEN", "scope": "user" }
        ]);
        let server = EmbeddedServer::new(segment_schema(segments)).expect("server");
        for viewer in ["alice", "bob"] {
            let mut wire = Wire::new(7);
            wire.secrets.push((format!("TOKEN@{viewer}"), format!("tok-{viewer}")));
            wire.viewer = Some(json!({ "id": viewer }));
            {
                let turn = server.kernel().host_turn(Some(viewer));
                turn.bind_test_identity(from_json_value(&json!({ "id": viewer })).expect("viewer"));
            }
            let response = run(&server, &mut wire);
            assert!(payload(&response, "BAD").is_none(), "{viewer}");
            assert_eq!(wire.server.app_received(), format!("AUTH tok-{viewer}").as_bytes(), "{viewer}");
            assert_eq!(wire.asked_for, vec![Some(viewer.to_string())], "the viewer reached the resolver");
        }
        let mut anonymous = Wire::new(7);
        anonymous.secrets.push(("TOKEN".to_string(), "app-token".to_string()));
        let response = run(&server, &mut anonymous);
        let bad = payload(&response, "BAD").expect("the send failed");
        assert_eq!(bad["kind"], json!("denied"), "{bad}");
        assert!(anonymous.asked.is_empty(), "no credential was asked without a viewer");
        assert!(anonymous.server.app_received().is_empty());
    }

    #[test]
    fn control_a_tls_send_of_a_credential_nobody_holds_fails_before_any_application_byte() {
        let segments = json!([{ "bytes": codec::base64_encode(b"AUTH "), "credential": "MISSING" }]);
        let server = EmbeddedServer::new(segment_schema(segments)).expect("server");
        let mut wire = Wire::new(7);
        let response = run(&server, &mut wire);
        let bad = payload(&response, "BAD").expect("the send failed");
        assert_eq!(bad["kind"], json!("denied"), "{bad}");
        assert!(answer_value(&response, "SENT").is_none());
        assert!(wire.server.app_received().is_empty(), "no application byte reached the peer");
        assert_eq!(wire.asked, vec!["MISSING".to_string()]);
    }

    #[test]
    fn control_a_tls_send_of_plain_bytes_asks_no_credential() {
        let server = EmbeddedServer::new(schema(vec![connect_tls(true, "localhost")], grants())).expect("server");
        let mut wire = Wire::new(7);
        let _ = run(&server, &mut wire);
        assert!(wire.asked.is_empty());
    }

    #[test]
    fn a_plain_socket_is_untouched_and_the_host_sees_the_plaintext() {
        let plain = json!(["os/tcp-connect", "localhost", 443, routes("CONNECTED")]);
        let server = EmbeddedServer::new(schema(vec![plain], grants())).expect("server");
        let mut wire = Wire::new(7);
        let _ = run(&server, &mut wire);
        assert!(
            wire.sent.iter().any(|raw| raw == b"ping"),
            "control: with no TLS argument the raw bytes are the program's"
        );
    }

    #[test]
    fn the_same_seed_and_clock_replay_byte_identical_wire_bytes_and_another_seed_does_not() {
        let sent = |seed| {
            let server =
                EmbeddedServer::new(schema(vec![connect_tls(true, "localhost")], grants()))
                    .expect("server");
            let mut wire = Wire::new(seed);
            let _ = run(&server, &mut wire);
            wire.sent
        };
        assert_eq!(sent(7), sent(7));
        assert_ne!(
            sent(7),
            sent(8),
            "control: another seed is another handshake"
        );
    }

    #[test]
    fn a_server_name_no_net_grant_names_is_denied_before_any_raw_ask() {
        let server = EmbeddedServer::new(schema(
            vec![connect_tls(true, "elsewhere.example")],
            grants(),
        ))
        .expect("server");
        let mut wire = Wire::new(7);
        let response = run(&server, &mut wire);
        assert_eq!(
            payload(&response, "BAD").expect("failure")["kind"],
            json!("denied")
        );
        assert!(wire.ops.is_empty(), "nothing connected");
    }

    fn env_grants() -> Json {
        json!({ "anchored": { "net": [{ "host": { "anchor": { "env": "TLS_PEER_HOST" } }, "port": { "literal": "443" }, "kinds": ["tcp"] }] } })
    }

    fn connect_need(host: &str) -> String {
        json!({ "need": "net", "host": host, "port": 443, "kinds": ["tcp"] }).to_string()
    }

    fn anchor_peer(server: &EmbeddedServer, host: &str) {
        let problems = server.set_os_anchors_json(&json!({ "env": { "TLS_PEER_HOST": host } }).to_string()).expect("anchors");
        assert_eq!(problems, "[]");
    }

    #[test]
    fn a_server_name_an_env_anchored_grant_names_connects_exactly_when_the_plain_connect_is_allowed() {
        let server = EmbeddedServer::new(schema(vec![connect_tls(true, "localhost")], env_grants())).expect("server");
        anchor_peer(&server, "localhost");
        assert!(server.os_allows_json(&connect_need("localhost"), Some("Main")).unwrap(), "the plain connect is allowed");
        let mut wire = Wire::new(7);
        let response = run(&server, &mut wire);
        assert!(payload(&response, "BAD").is_none(), "{:?}", payload(&response, "BAD"));
        assert_eq!(answer_value(&response, "GOT").expect("received")["data"], json!(codec::base64_encode(b"pong")));
        assert!(payload(&response, "CLOSED").is_some());
    }

    #[test]
    fn a_server_name_the_resolved_grants_do_not_name_is_refused_as_the_plain_connect_is() {
        let server = EmbeddedServer::new(schema(vec![connect_tls(true, "elsewhere.example")], env_grants())).expect("server");
        anchor_peer(&server, "localhost");
        assert!(!server.os_allows_json(&connect_need("elsewhere.example"), Some("Main")).unwrap(), "the plain connect is refused");
        let mut wire = Wire::new(7);
        let response = run(&server, &mut wire);
        let bad = payload(&response, "BAD").expect("failure");
        assert_eq!(bad["kind"], json!("denied"), "{bad}");
        let message = bad["error"].as_str().expect("error");
        assert!(message.starts_with("os/tcp-connect: ") && message.contains("elsewhere.example"), "{message}");
        assert!(wire.ops.is_empty(), "nothing connected");
    }

    #[test]
    fn edge_an_env_anchored_grant_the_host_never_placed_names_no_server() {
        let server = EmbeddedServer::new(schema(vec![connect_tls(true, "localhost")], env_grants())).expect("server");
        assert!(!server.os_allows_json(&connect_need("localhost"), Some("Main")).unwrap(), "the plain connect is refused");
        let mut wire = Wire::new(7);
        let response = run(&server, &mut wire);
        assert_eq!(payload(&response, "BAD").expect("failure")["kind"], json!("denied"));
        assert!(wire.ops.is_empty(), "nothing connected");
    }

    #[test]
    fn control_anchors_never_widen_a_literal_grant() {
        let server = EmbeddedServer::new(schema(vec![connect_tls(true, "elsewhere.example")], grants())).expect("server");
        anchor_peer(&server, "elsewhere.example");
        assert!(!server.os_allows_json(&connect_need("elsewhere.example"), Some("Main")).unwrap());
        let mut wire = Wire::new(7);
        let response = run(&server, &mut wire);
        assert_eq!(payload(&response, "BAD").expect("failure")["kind"], json!("denied"));
        assert!(wire.ops.is_empty(), "nothing connected");
    }

    #[test]
    fn a_certificate_the_roots_do_not_vouch_for_answers_kind_tls_and_closes_the_socket() {
        let server = EmbeddedServer::new(schema(vec![connect_tls(false, "localhost")], grants()))
            .expect("server");
        let mut wire = Wire::new(7);
        let response = run(&server, &mut wire);
        assert_eq!(
            payload(&response, "BAD").expect("failure")["kind"],
            json!("tls")
        );
        assert!(answer_value(&response, "CONNECTED").is_none());
        assert_eq!(
            wire.ops.last(),
            Some(&OsOp::Close),
            "the failed handshake closes the raw socket"
        );
    }

    #[test]
    fn os_tls_upgrade_turns_an_already_connected_socket_into_a_tls_stream() {
        let go = vec![
            json!(["os/tcp-connect", "localhost", 443]),
            json!(["os/tls-upgrade", 5, { "serverName": "localhost", "ca": pem() }, routes("CONNECTED")]),
        ];
        let server = EmbeddedServer::new(schema(go, grants())).expect("server");
        let mut wire = Wire::new(7);
        let response = run(&server, &mut wire);
        assert_eq!(
            answer_value(&response, "GOT").expect("received")["data"],
            json!(codec::base64_encode(b"pong"))
        );
        assert!(wire.sent.iter().all(|raw| !contains(raw, b"ping")));
    }

    #[test]
    fn a_bad_tls_argument_is_refused_as_invalid() {
        for (tls, refused_at_load) in [
            (json!(null), false),
            (json!({}), true),
            (json!({ "serverName": "localhost", "extra": 1 }), true),
            (json!({ "serverName": "localhost", "alpn": [""] }), false),
        ] {
            let go = vec![json!([
                "os/tcp-connect",
                "localhost",
                443,
                tls,
                routes("CONNECTED")
            ])];
            let by_default = EmbeddedServer::new(schema(go.clone(), grants())).err().map(|error| format!("{error:?}"));
            assert_eq!(by_default.as_ref().is_some_and(|error| error.contains("ORB_LOAD_OPTION_SHAPE")), refused_at_load, "{tls}: {by_default:?}");
            // Report: the subject is the run-time refusal of a bad TLS argument, literal or computed.
            let server = EmbeddedServer::with_load_check(schema(go, grants()), crate::config::LoadCheck::Report).expect("server");
            let mut wire = Wire::new(7);
            let response = run(&server, &mut wire);
            assert_eq!(
                payload(&response, "BAD").expect("failure")["kind"],
                json!("invalid"),
                "{tls}"
            );
        }
    }

    #[test]
    fn a_keyed_routed_recv_the_host_defers_completes_in_the_kernel_with_decrypted_plaintext() {
        let keyed = json!(["os/recv", 5, 4096, { "key": "r1", "emit": { "success": "GOT", "failure": "BAD" } }]);
        let server = EmbeddedServer::new(schema_recv(
            vec![connect_tls(true, "localhost")],
            grants(),
            keyed,
        ))
        .expect("server");
        let mut wire = Wire::new(7);
        let mut deferred_ask = None;
        let request = EventRequest {
            event: "GO".to_string(),
            target_trait: Some("Host".to_string()),
            ..Default::default()
        };
        let mut progress = server.start("Main", request).expect("start");
        let response = loop {
            match progress {
                ServerProgress::Done(response) => break response,
                ServerProgress::Await { flight, requests } => {
                    let replies = requests
                        .into_iter()
                        .map(|pending| IoReply {
                            id: pending.id,
                            answer: match &pending.request {
                                IoRequest::ReadRow { .. } => {
                                    IoAnswer::Row(Err("no row".to_string()))
                                }
                                IoRequest::Os {
                                    op: OsOp::Recv,
                                    key: Some(key),
                                    site: Some(_),
                                    args, principal: None, ..
                                } => {
                                    deferred_ask = Some((key.clone(), args.clone()));
                                    IoAnswer::ServiceDeferred
                                }
                                other => wire.answer(other),
                            },
                        })
                        .collect();
                    progress = server.resume(flight, replies).expect("resume");
                }
                ServerProgress::Queued { ticket } => panic!("queued {ticket}"),
            }
        };
        let (key, _) =
            deferred_ask.expect("the host was asked to defer the raw recv under the program's key");
        assert_eq!(key, host_key("r1"));
        assert!(
            answer_value(&response, "GOT").is_none(),
            "a deferring ask fires no route in its own dispatch"
        );
        assert!(server.kernel().tls_pending(&host_key("r1")));
        assert_eq!(
            server.kernel().tls_open_op_error(5, false),
            Some(OsErrorKind::Invalid),
            "a second recv on the parked socket is refused"
        );
        assert_eq!(
            server.kernel().tls_open_op_error(5, true),
            None,
            "control: a send may run beside the parked recv"
        );

        let raw = wire.os(OsOp::Recv, &[Value::Number(5.0), Value::Number(16384.0)]);
        let done = server.kernel().tls_complete(&host_key("r1"), raw).expect("parked");
        let TlsCompletion::Done(Ok(answer)) = done else {
            panic!("the raw bytes hold the whole reply: {done:?}")
        };
        assert_eq!(
            answer.get_path("data").as_deref(),
            Some(&Value::bytes(b"pong".to_vec()))
        );
        assert!(!server.kernel().tls_pending(&host_key("r1")));
        assert!(
            server
                .kernel()
                .tls_complete(&host_key("r1"), Ok(Value::Null))
                .is_none(),
            "control: a key parks one operation"
        );
    }

    #[test]
    fn a_partial_record_asks_the_host_for_more_raw_bytes_before_the_program_sees_anything() {
        let keyed = json!(["os/recv", 5, 4096, { "key": "r2", "emit": { "success": "GOT", "failure": "BAD" } }]);
        let server = EmbeddedServer::new(schema_recv(
            vec![connect_tls(true, "localhost")],
            grants(),
            keyed,
        ))
        .expect("server");
        let mut wire = Wire::new(7);
        let request = EventRequest {
            event: "GO".to_string(),
            target_trait: Some("Host".to_string()),
            ..Default::default()
        };
        let mut progress = server.start("Main", request).expect("start");
        loop {
            match progress {
                ServerProgress::Done(_) => break,
                ServerProgress::Await { flight, requests } => {
                    let replies = requests
                        .into_iter()
                        .map(|pending| IoReply {
                            id: pending.id,
                            answer: match &pending.request {
                                IoRequest::ReadRow { .. } => {
                                    IoAnswer::Row(Err("no row".to_string()))
                                }
                                IoRequest::Os {
                                    op: OsOp::Recv,
                                    key: Some(_),
                                    site: Some(_),
                                    ..
                                } => IoAnswer::ServiceDeferred,
                                other => wire.answer(other),
                            },
                        })
                        .collect();
                    progress = server.resume(flight, replies).expect("resume");
                }
                ServerProgress::Queued { ticket } => panic!("queued {ticket}"),
            }
        }
        let Ok(Value::Object(full)) =
            wire.os(OsOp::Recv, &[Value::Number(5.0), Value::Number(16384.0)])
        else {
            panic!("raw")
        };
        let Some(Value::Bytes(bytes)) = full.get("data") else {
            panic!("data")
        };
        let bytes = bytes.to_vec();
        let (head, tail) = bytes.split_at(bytes.len() - 3);
        let piece = |part: &[u8]| {
            Ok(Value::record([
                ("data", Value::bytes(part.to_vec())),
                ("eof", Value::Bool(false)),
            ]))
        };
        let first = server
            .kernel()
            .tls_complete(&host_key("r2"), piece(head))
            .expect("parked");
        assert!(
            matches!(first, TlsCompletion::Ask { op: OsOp::Recv, .. }),
            "{first:?}: the record is incomplete, so the kernel asks for more"
        );
        assert!(server.kernel().tls_pending(&host_key("r2")));
        let second = server
            .kernel()
            .tls_complete(&host_key("r2"), piece(tail))
            .expect("parked");
        let TlsCompletion::Done(Ok(answer)) = second else {
            panic!("{second:?}")
        };
        assert_eq!(
            answer.get_path("data").as_deref(),
            Some(&Value::bytes(b"pong".to_vec()))
        );
    }

    fn split_pong(wire: &mut Wire) -> (Vec<u8>, Vec<u8>) {
        let Ok(Value::Object(full)) =
            wire.os(OsOp::Recv, &[Value::Number(5.0), Value::Number(16384.0)])
        else {
            panic!("raw")
        };
        let Some(Value::Bytes(bytes)) = full.get("data") else {
            panic!("data")
        };
        let bytes = bytes.to_vec();
        let (head, tail) = bytes.split_at(bytes.len() - 3);
        (head.to_vec(), tail.to_vec())
    }

    fn piece(part: &[u8]) -> Result<Value, OsError> {
        Ok(Value::record([
            ("data", Value::bytes(part.to_vec())),
            ("eof", Value::Bool(false)),
        ]))
    }

    #[test]
    fn a_parked_recv_and_a_send_run_together_and_the_send_is_part_of_the_session_the_recv_completes_into(
    ) {
        let recv = json!(["os/recv", 5, 4096, { "key": "r1", "emit": { "success": "GOT", "failure": "BAD" } }]);
        let chain = vec![
            (
                "CONNECTED",
                vec![recv, json!(["os/send", 5, "cGluZw==", routes("SENT")])],
            ),
            ("SENT", vec![]),
            ("GOT", vec![]),
        ];
        let server = EmbeddedServer::new(schema_chain(
            vec![connect_tls(true, "localhost")],
            grants(),
            chain,
        ))
        .expect("server");
        let mut wire = Wire::new(7);
        wire.defer_recv = true;
        let response = run(&server, &mut wire);
        assert_eq!(
            answer_value(&response, "SENT"),
            Some(json!({ "bytes": 4.0 })),
            "the send completed while the recv was parked"
        );
        assert!(server.kernel().tls_pending(&host_key("r1")));
        assert_eq!(
            server.kernel().tls_open_op_error(5, true),
            None,
            "a send may follow beside the parked recv"
        );
        assert_eq!(
            server.kernel().tls_open_op_error(5, false),
            Some(OsErrorKind::Invalid),
            "control: a second recv may not"
        );
        let (head, tail) = split_pong(&mut wire);
        let first = server
            .kernel()
            .tls_complete(&host_key("r1"), piece(&head))
            .expect("parked");
        assert!(matches!(first, TlsCompletion::Ask { op: OsOp::Recv, .. }));
        let TlsCompletion::Done(Ok(answer)) = server
            .kernel()
            .tls_complete(&host_key("r1"), piece(&tail))
            .expect("parked")
        else {
            panic!("done")
        };
        assert_eq!(
            answer.get_path("data").as_deref(),
            Some(&Value::bytes(b"pong".to_vec()))
        );
        assert_eq!(
            server.kernel().tls_open_op_error(5, false),
            None,
            "once answered, the next recv may park"
        );
    }

    #[test]
    fn an_event_stream_style_long_recv_stays_parked_while_more_sends_go_out() {
        let recv = json!(["os/recv", 5, 4096, { "key": "sse", "emit": { "success": "GOT", "failure": "BAD" } }]);
        let chain = vec![
            (
                "CONNECTED",
                vec![recv, json!(["os/send", 5, "cGluZw==", routes("SENT")])],
            ),
            (
                "MORE",
                vec![json!(["os/send", 5, "cGluZw==", routes("SENT")])],
            ),
            ("SENT", vec![]),
            ("GOT", vec![]),
        ];
        let server = EmbeddedServer::new(schema_chain(
            vec![connect_tls(true, "localhost")],
            grants(),
            chain,
        ))
        .expect("server");
        let mut wire = Wire::new(7);
        wire.defer_recv = true;
        run(&server, &mut wire);
        let before = wire.sent.len();
        for _ in 0..3 {
            let response = run_event(&server, &mut wire, "MORE");
            assert_eq!(answer_value(&response, "SENT"), Some(json!({ "bytes": 4.0 })));
            let parked = wire.deferred.first().expect("the long recv was deferred");
            assert_eq!(crate::resumable::program_call_key(parked), "sse");
            assert!(
                server.kernel().tls_pending(parked),
                "the long recv is still parked"
            );
        }
        assert_eq!(
            wire.sent.len(),
            before + 3,
            "each later send reached the host as its own record"
        );
        assert!(
            wire.sent[before..]
                .windows(2)
                .all(|pair| pair[0] != pair[1]),
            "control: each record has its own sequence number, so none repeats"
        );
        let (head, tail) = split_pong(&mut wire);
        let parked = wire.deferred.first().expect("the long recv was deferred").clone();
        let first = server
            .kernel()
            .tls_complete(&parked, piece(&head))
            .expect("parked");
        assert!(matches!(first, TlsCompletion::Ask { .. }));
        let TlsCompletion::Done(Ok(answer)) = server
            .kernel()
            .tls_complete(&parked, piece(&tail))
            .expect("parked")
        else {
            panic!("done")
        };
        assert_eq!(
            answer.get_path("data").as_deref(),
            Some(&Value::bytes(b"pong".to_vec()))
        );
    }

    #[test]
    fn the_negotiated_alpn_protocol_is_part_of_the_connect_and_upgrade_answers() {
        let offer = |names: Json| {
            let tls = json!({ "serverName": "localhost", "ca": pem(), "alpn": names });
            let go = vec![json!([
                "os/tcp-connect",
                "localhost",
                443,
                tls,
                routes("CONNECTED")
            ])];
            let server =
                EmbeddedServer::new(schema_chain(go, grants(), vec![("CONNECTED", vec![])]))
                    .expect("server");
            let mut wire = Wire::new(7);
            let response = run(&server, &mut wire);
            answer_value(&response, "CONNECTED")
                .or_else(|| payload(&response, "BAD"))
                .expect("answered")
        };
        assert_eq!(
            offer(json!(["h2", "http/1.1"])),
            json!({ "sock": 5.0, "alpn": "http/1.1" }),
            "the server chose from the offer"
        );
        assert_eq!(
            offer(json!(["h2"]))["kind"],
            json!("tls"),
            "control: nothing in common, the server refuses the handshake"
        );
        assert_eq!(
            offer(json!([])),
            json!({ "sock": 5.0 }),
            "control: nothing offered, nothing negotiated"
        );
        let upgrade = vec![
            json!(["os/tcp-connect", "localhost", 443]),
            json!(["os/tls-upgrade", 5, { "serverName": "localhost", "ca": pem(), "alpn": ["http/1.1"] }, routes("CONNECTED")]),
        ];
        let server =
            EmbeddedServer::new(schema_chain(upgrade, grants(), vec![("CONNECTED", vec![])]))
                .expect("server");
        let response = run(&server, &mut Wire::new(7));
        assert_eq!(
            answer_value(&response, "CONNECTED"),
            Some(json!({ "sock": 5.0, "alpn": "http/1.1" }))
        );
    }

    #[test]
    fn several_tls_operations_in_one_step_each_run_once_though_the_step_replays() {
        let chain = vec![
            (
                "CONNECTED",
                vec![
                    json!(["os/send", 5, "cGluZw==", routes("SENT")]),
                    json!(["os/send", 5, "cGluZw==", routes("SENT")]),
                    json!(["os/recv", 5, 4096, routes("GOT")]),
                ],
            ),
            ("SENT", vec![]),
            ("GOT", vec![]),
        ];
        let server = EmbeddedServer::new(schema_chain(
            vec![connect_tls(true, "localhost")],
            grants(),
            chain,
        ))
        .expect("server");
        let mut wire = Wire::new(7);
        let response = run(&server, &mut wire);
        assert_eq!(answer_value(&response, "SENT"), Some(json!({ "bytes": 4.0 })));
        assert!(
            payload(&response, "BAD").is_none(),
            "a replay of the step does not write twice: {:?}",
            payload(&response, "BAD")
        );
        let records: Vec<&Vec<u8>> = wire.sent.iter().filter(|raw| raw[0] == 0x17).collect();
        assert_eq!(
            records.len(),
            2,
            "control: two sends, two application records, no third from a replay"
        );
        assert_ne!(
            records[0], records[1],
            "each record carries its own sequence number"
        );
    }

    fn streaming_schema(recvs: usize) -> orbital_core_base::schema::types::OrbitalSchema {
        let names: Vec<String> = (0..recvs).map(|i| format!("R{i}")).collect();
        let mut chain: Vec<(&str, Vec<Json>)> = vec![
            ("CONNECTED", vec![json!(["os/send", 5, "cGluZw==", routes("SENT")])]),
            ("SENT", vec![json!(["os/recv", 5, 4096, routes(&names[0])])]),
        ];
        for (i, name) in names.iter().enumerate() {
            let next = match names.get(i + 1) {
                Some(next) => json!(["os/recv", 5, 4096, routes(next)]),
                None => json!(["os/close", 5, routes("CLOSED")]),
            };
            chain.push((name.as_str(), vec![next]));
        }
        schema_chain(vec![connect_tls(true, "localhost")], grants(), chain)
    }

    fn received(response: &EventResponse, recvs: usize) -> Vec<u8> {
        (0..recvs)
            .flat_map(|i| {
                let got = answer_value(response, &format!("R{i}")).expect("each receive answered");
                codec::base64_decode(got["data"].as_str().expect("data")).expect("base64")
            })
            .collect()
    }

    #[test]
    fn a_long_download_keeps_one_session_and_delivers_every_byte_in_order() {
        let body: Vec<u8> = (0..65536u32).map(|i| (i % 251) as u8).collect();
        let recvs = 16;
        let server = EmbeddedServer::new(streaming_schema(recvs)).expect("server");
        let mut wire = Wire::new(7);
        wire.server = FakeServer::new(9).answering(body.clone());
        let response = run(&server, &mut wire);
        assert!(payload(&response, "BAD").is_none(), "{:?}", payload(&response, "BAD"));
        assert_eq!(received(&response, recvs), body, "every byte, in order, exactly once");
        assert!(payload(&response, "CLOSED").is_some());
        assert_eq!(server.kernel().tls.open_count(), 0, "the closed socket's session is gone");
    }

    #[test]
    fn a_deferred_recv_resumes_the_session_it_parked_and_rebuilds_nothing() {
        let body: Vec<u8> = (0..20000u32).map(|i| (i % 239) as u8).collect();
        let keyed = json!(["os/recv", 5, 65536, { "key": "r1", "emit": { "success": "GOT", "failure": "BAD" } }]);
        let server = EmbeddedServer::new(schema_recv(
            vec![connect_tls(true, "localhost")],
            grants(),
            keyed,
        ))
        .expect("server");
        let mut wire = Wire::new(7);
        wire.server = FakeServer::new(9).answering(body.clone());
        wire.defer_recv = true;
        let response = run(&server, &mut wire);
        assert!(payload(&response, "BAD").is_none());
        assert!(server.kernel().tls_pending(&host_key("r1")));
        assert_eq!(server.kernel().tls.open_count(), 1, "one session, held by the socket's actor");
        let mut got = Vec::new();
        let mut asks = 0;
        loop {
            let raw = wire.os(OsOp::Recv, &[Value::Number(5.0), Value::Number(16384.0)]);
            match server.kernel().tls_complete(&host_key("r1"), raw).expect("parked") {
                TlsCompletion::Ask { op, .. } => {
                    assert_eq!(op, OsOp::Recv, "a record split over raw reads asks for the rest");
                    asks += 1;
                }
                TlsCompletion::Done(Ok(answer)) => {
                    got.extend(answer.get_path("data").expect("data").bytes_view().expect("bytes").into_owned());
                    break;
                }
                TlsCompletion::Done(Err(error)) => panic!("{error:?}"),
            }
        }
        assert!(asks >= 1, "control: the first record spans more than one raw read");
        assert!(!got.is_empty() && body.starts_with(&got), "the decrypted head of the body");
        assert!(!server.kernel().tls_pending(&host_key("r1")), "the answered operation is no longer parked");
        assert_eq!(server.kernel().tls.pending_count(), 0);
        assert_eq!(server.kernel().tls.parks_count(), 0, "nothing is in flight on the socket");
    }

    #[test]
    fn a_hosts_os_tls_upgrade_is_unsupported() {
        assert!(OsOp::TlsUpgrade.is_kernel_owned());
        assert!(
            !OsOp::Send.is_kernel_owned(),
            "control: the raw ops are the host's"
        );
    }

    fn two_owner_schema() -> orbital_core_base::schema::types::OrbitalSchema {
        owners_schema(connect_tls(true, "localhost"))
    }

    fn plain_owner_schema() -> orbital_core_base::schema::types::OrbitalSchema {
        owners_schema(json!(["os/tcp-connect", "localhost", 443, routes("CONNECTED")]))
    }

    /// `Host` connects with `connect`, sends, then parks a keyed receive `r1`; `Other` sends on the same socket.
    fn owners_schema(connect: Json) -> orbital_core_base::schema::types::OrbitalSchema {
        let step = |event: &str, effects: Vec<Json>| json!({ "from": "idle", "to": "idle", "event": event, "effects": effects });
        let host = vec![
            step("GO", vec![connect]),
            step("CONNECTED", vec![json!(["os/send", 5, "cGluZw==", routes("SENT")])]),
            step("SENT", vec![json!(["os/recv", 5, 4096, { "key": "r1", "emit": { "success": "GOT", "failure": "BAD" } }])]),
            step("GOT", vec![]),
            step("CLOSED", vec![]),
            step("BAD", vec![]),
        ];
        let other = vec![
            step("POKE", vec![json!(["os/send", 5, "cGluZw==", { "emit": { "success": "PEER_SENT", "failure": "PEER_BAD" } }])]),
            step("PEER_SENT", vec![]),
            step("PEER_BAD", vec![]),
        ];
        let machine = |transitions: Vec<Json>| json!({ "states": [{ "name": "idle", "isInitial": true }], "transitions": transitions });
        from_json_value(&json!({
            "name": "App",
            "typeContractVersion": 1,
            "osGrants": grants(),
            "orbitals": [{
                "name": "Main",
                "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [
                    { "name": "Host", "linkedEntity": "Job", "stateMachine": machine(host) },
                    { "name": "Other", "linkedEntity": "Job", "stateMachine": machine(other) }
                ]
            }]
        }))
        .expect("schema")
    }

    #[test]
    fn two_owners_on_one_tls_socket_at_once_are_refused_naming_both() {
        let server = EmbeddedServer::new(two_owner_schema()).expect("server");
        let mut wire = Wire::new(7);
        wire.defer_recv = true;
        let _ = run(&server, &mut wire);
        assert!(server.kernel().tls_pending(&host_key("r1")), "Host's receive is parked on the socket");
        let refused = run_on(&server, &mut wire, "Other", "POKE");
        assert!(answer_value(&refused, "PEER_SENT").is_none(), "another owner's send does not run beside Host's receive");
        let bad = payload(&refused, "PEER_BAD").expect("the send was refused");
        assert_eq!(bad["kind"], json!("invalid"), "{bad}");
        assert_eq!(
            bad["error"],
            json!("os/send: socket 5 is in use by Host row singleton in the program session (os/recv key r1, parked); asked by Other row singleton in the program session"),
            "{bad}"
        );
        assert_eq!(wire.server.app_received(), b"ping", "no second request reached the peer");

        let raw = wire.os(OsOp::Recv, &[Value::Number(5.0), Value::Number(16384.0)]);
        let done = server.kernel().tls_complete(&host_key("r1"), raw).expect("parked");
        assert!(matches!(done, TlsCompletion::Done(Ok(_))), "{done:?}");
        let reused = run_on(&server, &mut wire, "Other", "POKE");
        assert_eq!(
            answer_value(&reused, "PEER_SENT"),
            Some(json!({ "bytes": 4.0 })),
            "control: once Host's operation ended, the next owner uses the socket, as a pooled socket is handed on"
        );
        assert!(payload(&reused, "PEER_BAD").is_none());
        assert_eq!(wire.server.app_received(), b"pingping");
    }

    #[test]
    fn a_send_after_the_tls_session_failed_answers_closed_and_never_reaches_the_host_as_plaintext() {
        let chain = vec![
            ("CONNECTED", vec![]),
            ("READ", vec![json!(["os/recv", 5, 4096, routes("GOT")])]),
            ("GOT", vec![]),
            ("WRITE", vec![json!(["os/send", 5, "cGluZw==", routes("SENT")])]),
            ("SENT", vec![]),
            ("CLOSE", vec![json!(["os/close", 5, routes("CLOSED")])]),
        ];
        let server = EmbeddedServer::new(schema_chain(vec![connect_tls(true, "localhost")], grants(), chain)).expect("server");
        let mut wire = Wire::new(7);
        let _ = run(&server, &mut wire);
        let mut corrupted = false;
        let read = run_intercepting(&server, &mut wire, "Host", "READ", &mut |request| match request {
            IoRequest::Os { op: OsOp::Recv, .. } if !corrupted => {
                corrupted = true;
                Some(IoAnswer::Os(piece(&[0x17, 0x03, 0x03, 0x00, 0x05, 1, 2, 3, 4, 5]).map(Into::into)))
            }
            _ => None,
        });
        assert!(answer_value(&read, "GOT").is_none());
        assert!(payload(&read, "BAD").is_some(), "the session failed on a record it cannot decrypt");
        assert_eq!(server.kernel().tls.tombstone_count(), 1);
        let sent_before = wire.sent.len();
        let write = run_event(&server, &mut wire, "WRITE");
        assert!(answer_value(&write, "SENT").is_none(), "the send did not reach the host");
        let bad = payload(&write, "BAD").expect("the send failed");
        assert_eq!(bad["kind"], json!("closed"), "{bad}");
        assert_eq!(bad["error"], json!("os/send: not an open socket"), "{bad}");
        assert_eq!(wire.sent.len(), sent_before, "no byte, and no plaintext, went to the host");
        let close = run_event(&server, &mut wire, "CLOSE");
        assert!(payload(&close, "CLOSED").is_some(), "control: the program's close reaches the host");
        assert_eq!(server.kernel().tls.tombstone_count(), 0, "and ends the tombstone");
    }

    #[test]
    fn a_dispatch_dropped_after_its_tls_read_leaves_the_next_read_intact() {
        let segments = json!([{ "bytes": codec::base64_encode(b"AUTH "), "credential": "K" }]);
        let chain = vec![
            ("CONNECTED", vec![json!(["os/send", 5, "cGluZw==", routes("SENT")])]),
            ("SENT", vec![]),
            (
                "READ",
                vec![json!(["os/recv", 5, 2, routes("GOT")]), json!(["os/send", 5, segments, routes("SENT")])],
            ),
            ("GOT", vec![]),
            ("READ2", vec![json!(["os/recv", 5, 4096, routes("GOT2")])]),
            ("GOT2", vec![]),
        ];
        let server = EmbeddedServer::new(schema_chain(vec![connect_tls(true, "localhost")], grants(), chain)).expect("server");
        let mut wire = Wire::new(7);
        let _ = run(&server, &mut wire);
        let request = EventRequest { event: "READ".to_string(), target_trait: Some("Host".to_string()), ..Default::default() };
        let mut progress = server.start("Main", request).expect("start");
        loop {
            match progress {
                ServerProgress::Await { flight, requests } => {
                    if requests.iter().any(|pending| matches!(pending.request, IoRequest::Secret { .. })) {
                        assert!(server.abandon(flight), "the read's dispatch is dropped after its read took the reply off the wire");
                        break;
                    }
                    let replies = requests
                        .into_iter()
                        .map(|pending| IoReply {
                            id: pending.id,
                            answer: match &pending.request {
                                IoRequest::ReadRow { .. } => IoAnswer::Row(Err("no row".to_string())),
                                other => wire.answer(other),
                            },
                        })
                        .collect();
                    progress = server.resume(flight, replies).expect("resume");
                }
                ServerProgress::Done(_) => panic!("the read's dispatch ended before its send asked for its credential"),
                ServerProgress::Queued { ticket } => panic!("queued {ticket}"),
            }
        }
        let next = run_event(&server, &mut wire, "READ2");
        let got = answer_value(&next, "GOT2").expect("the next read answered");
        assert_eq!(
            got["data"],
            json!(codec::base64_encode(b"ng")),
            "the session still holds the reply bytes the dropped read took off the wire past the two it delivered"
        );
    }

    #[test]
    fn a_dispatch_dropped_while_its_raw_send_is_out_ends_the_session() {
        let chain = vec![
            ("CONNECTED", vec![]),
            ("WRITE", vec![json!(["os/send", 5, "cGluZw==", routes("SENT")])]),
            ("SENT", vec![]),
            ("READ", vec![json!(["os/recv", 5, 4096, routes("GOT")])]),
            ("GOT", vec![]),
        ];
        let server = EmbeddedServer::new(schema_chain(vec![connect_tls(true, "localhost")], grants(), chain)).expect("server");
        let mut wire = Wire::new(7);
        let _ = run(&server, &mut wire);
        assert_eq!(server.kernel().tls.open_count(), 1);
        let request = EventRequest { event: "WRITE".to_string(), target_trait: Some("Host".to_string()), ..Default::default() };
        let mut progress = server.start("Main", request).expect("start");
        loop {
            match progress {
                ServerProgress::Await { flight, requests } => {
                    if requests.iter().any(|pending| matches!(pending.request, IoRequest::Os { op: OsOp::Send, .. })) {
                        assert!(server.abandon(flight), "the write's dispatch is dropped with its raw send out");
                        break;
                    }
                    let replies = requests
                        .into_iter()
                        .map(|pending| IoReply {
                            id: pending.id,
                            answer: match &pending.request {
                                IoRequest::ReadRow { .. } => IoAnswer::Row(Err("no row".to_string())),
                                other => wire.answer(other),
                            },
                        })
                        .collect();
                    progress = server.resume(flight, replies).expect("resume");
                }
                ServerProgress::Done(_) => panic!("the write's dispatch ended before its raw send"),
                ServerProgress::Queued { ticket } => panic!("queued {ticket}"),
            }
        }
        assert_eq!(server.kernel().tls.open_count(), 0, "a session whose record never reached the wire no longer matches it");
        assert_eq!(server.kernel().tls.parks_count(), 0);
        assert_eq!(server.kernel().tls.tombstone_count(), 1, "the raw socket may still be open");
        let read = run_event(&server, &mut wire, "READ");
        let bad = payload(&read, "BAD").expect("the read is refused");
        assert_eq!(bad["kind"], json!("closed"), "{bad}");
        assert!(answer_value(&read, "GOT").is_none());
    }

    #[test]
    fn every_tls_table_returns_to_zero_once_the_socket_is_closed() {
        let server = EmbeddedServer::new(schema(vec![connect_tls(true, "localhost")], grants())).expect("server");
        let mut wire = Wire::new(7);
        let response = run(&server, &mut wire);
        assert!(payload(&response, "CLOSED").is_some());
        let tls = &server.kernel().tls;
        assert_eq!(
            (tls.open_count(), tls.plain_hold_count(), tls.pending_count(), tls.parks_count(), tls.tombstone_count()),
            (0, 0, 0, 0, 0)
        );
    }

    /// A host that closes a raw socket for the kernel as the wire's own close does, and records each close.
    struct FakeHost {
        closes: Mutex<Vec<i64>>,
        closed: Arc<Mutex<HashSet<i64>>>,
    }

    impl crate::kernel::SessionPending for FakeHost {
        fn pending(&self, _session: &str) -> bool {
            false
        }

        fn close_socket(&self, sock: i64) -> Option<Result<(), OsError>> {
            self.closes.lock().push(sock);
            self.closed.lock().insert(sock);
            Some(Ok(()))
        }
    }

    /// A host whose destructor records whether the table's host could be read while it ran.
    struct DropProbe {
        sockets: Arc<TlsSockets>,
        free: Arc<Mutex<Option<bool>>>,
    }

    impl crate::kernel::SessionPending for DropProbe {
        fn pending(&self, _session: &str) -> bool {
            false
        }
    }

    impl Drop for DropProbe {
        fn drop(&mut self) {
            let sockets = Arc::clone(&self.sockets);
            let (read, done) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = sockets.host.get();
                let _ = read.send(());
            });
            *self.free.lock() = Some(done.recv_timeout(std::time::Duration::from_secs(1)).is_ok());
        }
    }

    fn probe(sockets: &Arc<TlsSockets>) -> (Arc<DropProbe>, Arc<Mutex<Option<bool>>>) {
        let free = Arc::new(Mutex::new(None));
        (Arc::new(DropProbe { sockets: Arc::clone(sockets), free: Arc::clone(&free) }), free)
    }

    fn silent_host() -> Arc<FakeHost> {
        Arc::new(FakeHost { closes: Mutex::new(Vec::new()), closed: Arc::default() })
    }

    #[test]
    fn end_program_drops_an_unused_host_outside_the_lock() {
        let sockets = Arc::new(TlsSockets::default());
        sockets.set_host(silent_host());
        let (unused, free) = probe(&sockets);
        sockets.end_program(Some(unused));
        assert_eq!(*free.lock(), Some(true));
    }

    #[test]
    fn set_host_drops_the_replaced_host_outside_the_lock() {
        let sockets = Arc::new(TlsSockets::default());
        let (replaced, free) = probe(&sockets);
        sockets.set_host(replaced);
        sockets.set_host(silent_host());
        assert_eq!(*free.lock(), Some(true));
    }

    #[test]
    fn end_program_keeps_the_first_host_it_holds() {
        let sockets = TlsSockets::default();
        let first = silent_host();
        let second = silent_host();
        sockets.end_program(Some(first.clone()));
        sockets.note_opened(4);
        sockets.end_program(Some(second.clone()));
        assert_eq!(*first.closes.lock(), vec![4]);
        assert!(second.closes.lock().is_empty());
    }

    fn hosted(server: &EmbeddedServer, wire: &Wire) -> Arc<FakeHost> {
        let host = Arc::new(FakeHost { closes: Mutex::new(Vec::new()), closed: Arc::clone(&wire.closed) });
        server.kernel().set_session_pending(host.clone());
        host
    }

    fn in_session(wire: &mut Wire, session: Option<&str>) {
        wire.viewer = session.map(|id| json!({ "id": id }));
    }

    fn session_key(session: &str, key: &str) -> String {
        crate::resumable::host_call_key(Some(session), "Host", "", key)
    }

    /// (TLS sessions, plain holds, parked keys, TLS operations in flight, tombstones).
    fn tables(server: &EmbeddedServer) -> (usize, usize, usize, usize, usize) {
        let tls = &server.kernel().tls;
        (tls.open_count(), tls.plain_hold_count(), tls.pending_count(), tls.parks_count(), tls.tombstone_count())
    }

    #[test]
    fn a_session_freed_while_its_tls_recv_is_in_flight_closes_the_socket_and_a_later_operation_answers_closed() {
        let server = EmbeddedServer::new(two_owner_schema()).expect("server");
        let mut wire = Wire::new(7);
        let host = hosted(&server, &wire);
        wire.defer_recv = true;
        in_session(&mut wire, Some("ana"));
        let _ = run(&server, &mut wire);
        let parked = session_key("ana", "r1");
        assert!(server.kernel().tls_pending(&parked), "ana's receive is parked on the socket");
        server.kernel().free_session("ana");
        assert_eq!(*host.closes.lock(), vec![5], "the kernel closed the raw socket of the owner that ended");
        assert!(!server.kernel().tls_pending(&parked), "the ended session's park went with it");
        assert_eq!(tables(&server), (0, 0, 0, 0, 1), "only the closed id's tombstone is left");
        in_session(&mut wire, None);
        let later = run_on(&server, &mut wire, "Other", "POKE");
        let bad = payload(&later, "PEER_BAD").expect("the send is refused");
        assert_eq!(bad["kind"], json!("closed"), "{bad}");
        assert!(answer_value(&later, "PEER_SENT").is_none());
    }

    // EXEC-CONC-7: program/close ends the guest's process, so the sockets it opened and still holds close with it.
    #[test]
    fn exec_conc_7_ending_a_program_closes_the_plain_socket_it_opened_and_still_holds() {
        let plain = json!(["os/tcp-connect", "localhost", 443, routes("CONNECTED")]);
        let guest = EmbeddedServer::new(schema_chain(vec![plain.clone()], grants(), vec![("CONNECTED", vec![])])).expect("guest");
        let mut wire = Wire::new(7);
        let _ = run(&guest, &mut wire);
        assert_eq!(guest.kernel().tls.opened_count(), 1, "the connect's socket is the program's, parked in a pool");
        let closer = hosted(&guest, &wire);
        guest.kernel().tls.end_program(guest.kernel().tls.host_handle());
        assert_eq!(*closer.closes.lock(), vec![5], "the kernel closed the socket the ended program held");
        assert_eq!(guest.kernel().tls.opened_count(), 0);
    }

    #[test]
    fn exec_conc_7_ending_a_program_closes_the_tls_socket_it_opened_and_still_holds() {
        let chain = vec![("CONNECTED", vec![])];
        let guest = EmbeddedServer::new(schema_chain(vec![connect_tls(true, "localhost")], grants(), chain)).expect("guest");
        let mut wire = Wire::new(7);
        let _ = run(&guest, &mut wire);
        assert_eq!(guest.kernel().tls.open_count(), 1);
        let host = hosted(&guest, &wire);
        guest.kernel().tls.end_program(guest.kernel().tls.host_handle());
        assert_eq!(*host.closes.lock(), vec![5]);
        assert_eq!(guest.kernel().tls.open_count(), 0);
        assert_eq!(guest.kernel().tls.opened_count(), 0);
    }

    #[test]
    fn exec_conc_7_ending_a_program_closes_the_listener_socket_it_opened() {
        let guest = EmbeddedServer::new(schema_chain(vec![], grants(), vec![])).expect("guest");
        let wire = Wire::new(7);
        let answer = Ok(Value::record([("sock", Value::Number(6.0)), ("port", Value::Number(80.0))]));
        guest.kernel().program_turn().note_socket_ownership(OsOp::TcpListen, &[], Some("listen-key"), &answer);
        assert_eq!(guest.kernel().tls.opened_count(), 1, "the listener's socket is the program's");
        let host = hosted(&guest, &wire);
        guest.kernel().tls.end_program(guest.kernel().tls.host_handle());
        assert_eq!(*host.closes.lock(), vec![6]);
        assert_eq!(guest.kernel().tls.opened_count(), 0);
    }

    #[test]
    fn exec_conc_7_a_hosted_guest_closes_its_sockets_through_its_own_host_never_its_openers() {
        let opener = EmbeddedServer::new(schema_chain(vec![], grants(), vec![])).expect("opener");
        let guest = EmbeddedServer::new(schema_chain(vec![], grants(), vec![])).expect("guest");
        let wire = Wire::new(7);
        let openers = hosted(&opener, &wire);
        let own = hosted(&guest, &wire);
        guest.kernel().tls.note_opened(3);
        guest.kernel().tls.end_program(opener.kernel().tls.host_handle());
        assert_eq!(*own.closes.lock(), vec![3], "the guest's id closes on the guest's host");
        assert!(openers.closes.lock().is_empty(), "the opener's socket 3 (its listener) is not the guest's to close");
    }

    #[test]
    fn exec_conc_7_ending_a_program_closes_a_socket_its_listener_accepted() {
        let guest = EmbeddedServer::new(schema_chain(vec![], grants(), vec![])).expect("guest");
        let wire = Wire::new(7);
        let listening = Ok(Value::record([("sock", Value::Number(6.0))]));
        guest.kernel().program_turn().note_socket_ownership(OsOp::TcpListen, &[], Some("listen-key"), &listening);
        let accepted = Ok(Value::record([("sock", Value::Number(9.0)), ("peer", Value::string("1.2.3.4:5".to_string()))]));
        guest.kernel().tls.note_stream_message("listen-key", &accepted);
        guest.kernel().tls.note_stream_message("other-key", &Ok(Value::record([("sock", Value::Number(11.0))])));
        assert_eq!(guest.kernel().tls.opened_count(), 2, "the listener and its accepted connection; a stranger's message is nobody's");
        let host = hosted(&guest, &wire);
        guest.kernel().tls.end_program(guest.kernel().tls.host_handle());
        let mut closed = host.closes.lock().clone();
        closed.sort();
        assert_eq!(closed, vec![6, 9]);
    }

    #[test]
    fn exec_conc_7_a_guest_ended_by_its_openers_session_end_closes_the_socket_it_opened() {
        let opener = EmbeddedServer::new(schema_chain(vec![], grants(), vec![])).expect("opener");
        let wire = Wire::new(7);
        let host = hosted(&opener, &wire);
        let source = Arc::new(crate::entity_source::InMemoryEntityCache::new());
        let guest_kernel = RuntimeKernel::new(RuntimeEnvironment::Server, source.clone() as Arc<dyn EntitySource>, Default::default());
        guest_kernel.tls.note_opened(5);
        let mut guest = GuestSession::fresh(guest_kernel, source, None);
        guest.opener_session = Some("ana".to_string());
        guest.owner = super::dispatch_scope::ProcessId::from(&super::dispatch_scope::SessionKey::viewer("ana").unwrap());
        opener.kernel().session_lives.link_guest(&guest.owner, "guest-1");
        opener.kernel().guests.write().insert("guest-1".to_string(), guest);
        opener.kernel().session_lives.end("ana", true);
        assert_eq!(*host.closes.lock(), vec![5], "the guest ended with its opener's session and its socket closed with it");
        assert!(opener.kernel().guests.read().get("guest-1").is_none());
    }

    #[test]
    fn exec_conc_7_control_a_socket_the_program_closed_itself_is_not_closed_again_and_another_program_keeps_its_own() {
        let plain = json!(["os/tcp-connect", "localhost", 443, routes("CONNECTED")]);
        let closing = vec![("CONNECTED", vec![json!(["os/close", 5, routes("CLOSED")])])];
        let guest = EmbeddedServer::new(schema_chain(vec![plain.clone()], grants(), closing)).expect("guest");
        let mut wire = Wire::new(7);
        let _ = run(&guest, &mut wire);
        assert_eq!(guest.kernel().tls.opened_count(), 0, "the program's own os/close ended the id");
        let host_program = EmbeddedServer::new(schema_chain(vec![plain], grants(), vec![("CONNECTED", vec![])])).expect("host");
        let mut host_wire = Wire::new(7);
        let _ = run(&host_program, &mut host_wire);
        let recorded = hosted(&guest, &wire);
        guest.kernel().tls.end_program(guest.kernel().tls.host_handle());
        assert!(recorded.closes.lock().is_empty(), "nothing left to close");
        assert_eq!(host_program.kernel().tls.opened_count(), 1, "control: the host program's own socket stays open");
    }

    #[test]
    fn a_keyed_row_dropped_while_its_tls_recv_is_in_flight_closes_the_socket_and_its_parked_recv_answers_closed() {
        let server = EmbeddedServer::new(two_owner_schema()).expect("server");
        let mut wire = Wire::new(7);
        let host = hosted(&server, &wire);
        wire.defer_recv = true;
        let _ = run(&server, &mut wire);
        assert!(server.kernel().tls_pending(&host_key("r1")));
        let _ = server.kernel().program_turn().drop_keyed_row("Host", crate::process_result::RUNTIME_SINGLETON);
        assert_eq!(*host.closes.lock(), vec![5], "the kernel closed the raw socket of the row that was dropped");
        assert_eq!(server.kernel().tls.open_count(), 0);
        assert!(server.kernel().tls_pending(&host_key("r1")), "the parked receive waits for the completion the close brings");
        let raw = wire.os(OsOp::Recv, &[Value::Number(5.0), Value::Number(16384.0)]);
        assert!(raw.is_err(), "the host's raw socket is closed: {raw:?}");
        let done = server.kernel().tls_complete(&host_key("r1"), raw).expect("parked");
        let TlsCompletion::Done(Err(error)) = done else { panic!("a refusal, not a hang: {done:?}") };
        assert_eq!(error.kind, OsErrorKind::Closed, "{error:?}");
        assert_eq!(tables(&server), (0, 0, 0, 0, 1));
        let later = run_on(&server, &mut wire, "Other", "POKE");
        assert_eq!(payload(&later, "PEER_BAD").expect("the send is refused")["kind"], json!("closed"));
    }

    #[test]
    fn control_an_idle_tls_socket_survives_its_last_users_session_and_serves_the_next_owner() {
        let server = EmbeddedServer::new(two_owner_schema()).expect("server");
        let mut wire = Wire::new(7);
        let host = hosted(&server, &wire);
        in_session(&mut wire, Some("ana"));
        let _ = run(&server, &mut wire);
        assert_eq!(tables(&server), (1, 0, 0, 0, 0), "ana's receive answered: nothing is in flight");
        server.kernel().free_session("ana");
        assert!(host.closes.lock().is_empty(), "an idle socket has no holder to end");
        assert_eq!(tables(&server), (1, 0, 0, 0, 0));
        in_session(&mut wire, None);
        let next = run_on(&server, &mut wire, "Other", "POKE");
        assert_eq!(answer_value(&next, "PEER_SENT"), Some(json!({ "bytes": 4.0 })), "{:?}", payload(&next, "PEER_BAD"));
    }

    #[test]
    fn two_owners_on_one_plain_socket_at_once_are_refused_naming_both() {
        let server = EmbeddedServer::new(plain_owner_schema()).expect("server");
        let mut wire = Wire::new(7);
        wire.plain = true;
        wire.defer_recv = true;
        let _ = run(&server, &mut wire);
        assert!(server.kernel().tls_pending(&host_key("r1")), "Host's receive is parked on the plain socket");
        assert_eq!(tables(&server), (0, 1, 1, 0, 0));
        let refused = run_on(&server, &mut wire, "Other", "POKE");
        assert!(answer_value(&refused, "PEER_SENT").is_none(), "another owner's send does not run beside Host's receive");
        let bad = payload(&refused, "PEER_BAD").expect("the send was refused");
        assert_eq!(bad["kind"], json!("invalid"), "{bad}");
        assert_eq!(
            bad["error"],
            json!("os/send: socket 5 is in use by Host row singleton in the program session (os/recv key r1, parked); asked by Other row singleton in the program session"),
            "{bad}"
        );
        assert_eq!(wire.sent, vec![b"ping".to_vec()], "no second request reached the host");
        let done = server.kernel().tls_complete(&host_key("r1"), piece(b"pong")).expect("parked");
        let TlsCompletion::Done(Ok(answer)) = done else { panic!("{done:?}") };
        assert_eq!(answer.get_path("data").as_deref(), Some(&Value::bytes(b"pong".to_vec())), "the host's outcome is the program's as it stands");
        assert_eq!(tables(&server), (0, 0, 0, 0, 0));
        let reused = run_on(&server, &mut wire, "Other", "POKE");
        assert_eq!(answer_value(&reused, "PEER_SENT"), Some(json!({ "bytes": 4.0 })), "control: once Host's receive ended, the next owner uses the socket");
        assert_eq!(tables(&server), (0, 0, 0, 0, 0));
    }

    #[test]
    fn a_plain_socket_whose_holder_ends_mid_operation_is_closed() {
        let server = EmbeddedServer::new(plain_owner_schema()).expect("server");
        let mut wire = Wire::new(7);
        wire.plain = true;
        let host = hosted(&server, &wire);
        wire.defer_recv = true;
        in_session(&mut wire, Some("ana"));
        let _ = run(&server, &mut wire);
        assert!(server.kernel().tls_pending(&session_key("ana", "r1")));
        server.kernel().free_session("ana");
        assert_eq!(*host.closes.lock(), vec![5], "the kernel closed the raw socket of the owner that ended");
        assert_eq!(tables(&server), (0, 0, 0, 0, 0), "the host confirmed the close, so nothing is left");
        in_session(&mut wire, None);
        let later = run_on(&server, &mut wire, "Other", "POKE");
        assert_eq!(payload(&later, "PEER_BAD").expect("the send is refused")["kind"], json!("closed"));
        assert_eq!(tables(&server), (0, 0, 0, 0, 0));
    }

    #[test]
    fn control_a_plain_socket_used_by_one_owner_after_another_is_never_refused() {
        let server = EmbeddedServer::new(plain_owner_schema()).expect("server");
        let mut wire = Wire::new(7);
        wire.plain = true;
        let _ = run(&server, &mut wire);
        assert_eq!(tables(&server), (0, 0, 0, 0, 0), "nothing is in flight once Host's receive answered");
        for _ in 0..2 {
            let next = run_on(&server, &mut wire, "Other", "POKE");
            assert_eq!(answer_value(&next, "PEER_SENT"), Some(json!({ "bytes": 4.0 })), "{:?}", payload(&next, "PEER_BAD"));
        }
        assert_eq!(wire.sent.len(), 3);
        assert_eq!(tables(&server), (0, 0, 0, 0, 0));
    }

    #[test]
    fn a_cancelled_parked_plain_recv_releases_the_socket_for_the_next_owner() {
        let sockets = TlsSockets::default();
        let owner = |name: &str| OwnerLabel { session: None, trait_name: name.to_string(), row: String::new() };
        let hold = sockets.plain.lock().begin(5, OsOp::Recv, Some(&owner("Host")), Some("k")).expect("held");
        sockets.park_plain("k", 5, hold);
        assert!(sockets.plain.lock().begin(5, OsOp::Send, Some(&owner("Other")), None).is_err(), "held by Host");
        sockets.cancelled("k");
        assert_eq!((sockets.plain_hold_count(), sockets.pending_count()), (0, 0));
        assert!(sockets.plain.lock().begin(5, OsOp::Send, Some(&owner("Other")), None).is_ok(), "control: the socket is free again");
    }

    #[test]
    fn tombstones_the_host_confirmed_closed_are_bounded_and_open_ones_stay() {
        let sockets = TlsSockets::default();
        sockets.tombstone(1, false);
        for sock in 2..(CLOSED_TOMBSTONES as i64 + 12) {
            sockets.tombstone(sock, true);
        }
        assert_eq!(sockets.tombstone_count(), CLOSED_TOMBSTONES + 1, "the closed ones are bounded");
        assert!(sockets.tombstoned(1, OsOp::Send), "an id the host never confirmed closed stays");
        assert!(!sockets.tombstoned(2, OsOp::Send), "the oldest closed one went: the host answers it `closed` itself");
        assert!(sockets.tombstoned(CLOSED_TOMBSTONES as i64 + 11, OsOp::Send));
    }
}
