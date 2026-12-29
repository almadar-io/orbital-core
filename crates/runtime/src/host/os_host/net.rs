//! The `net` family: TCP, UDP and DNS. `os/tcp-listen` is a keyed stream: it answers the bound listener at once and
//! hands each accepted connection to the completion sink as an event of the call's `onMessage` route, until the
//! key is cancelled or the listener closed. Port watching answers `unsupported`.
//!
//! Grant rules. Every target is checked with `net_allows(host, port, kind)` before any syscall, spelled exactly
//! as the program wrote it. `os/dns-resolve` checks `net_allows(name, 0, tcp)` or `(name, 0, udp)`: a grant
//! entry `name:0` lets that name be resolved. An outbound destination named by a host name (connect, sendto) is
//! resolved, every resolved address must be public (`is_public_address`, the helper the http transport uses),
//! and the connection goes to those checked addresses; a destination written as an IP literal is exactly what
//! the grant names, so it is not re-checked. Binding is local and is not re-checked, and `dns-resolve` returns
//! addresses without connecting, so it reports private ones too.
//!
//! Bounded I/O. A stream socket's read waits until data arrives, the peer closes, or the program closes or shuts the
//! socket down: the host picks no read deadline, so how long a read may wait is the program's declared deadline. Writes,
//! and a datagram socket's reads, carry a timeout of [`IO_TIMEOUT`] (5 s) and answer `timeout` past it. `recv` returns at
//! most `count` bytes (at most [`MAX_RECV`]) from one read.
//!
//! Ordered writes. Every `send` on a socket takes a turn in call order and writes only after the turn before it has
//! ended, so a keyed `send` (written on a thread of its own) and an unkeyed one never interleave their bytes.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::completion::{Completions, RunLaterError};
use super::args::{arg_bytes, arg_i64, arg_opt, arg_str, bytes_value, denied};
use super::read_gate::KeptBytes;
use super::{workers, AnswerTarget, HandleSlab, IdCounter, Keyed, OsHost};
use crate::resumable::CallSite;
use orbital_core_base::http_wire::is_public_address;
use orbital_core_base::os::{OsError, OsErrorKind, OsOp};
use orbital_core_base::os_grants::NetKind;
use orbital_core_base::value::{Value, ValueMap};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use orbital_core_base::sync::{Condvar, Mutex};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

pub(crate) const IO_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const MAX_RECV: usize = 64 * 1024 * 1024;
const MAX_DATAGRAM: usize = 65_535;
/// How long an accept loop sleeps when no connection is waiting before it looks again for a cancel or a close.
const ACCEPT_POLL: Duration = Duration::from_millis(20);
/// How long a listener waits after an accept that failed for want of a resource (descriptors, buffers, memory).
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);

pub(super) enum SockEntry {
    Stream(TcpStream),
    Listener(TcpListener),
    Datagram(UdpSocket),
}

/// Open sockets; ids come from the counter shared with the fs table, so an id names one handle. Shared with the
/// accept loops, which add each accepted connection.
#[derive(Clone)]
pub struct NetTable {
    pub(super) socks: Arc<HandleSlab<SockEntry>>,
    /// Each stream socket's writes, in the order their asks were made.
    writes: Arc<Mutex<HashMap<i64, Arc<WriteQueue>>>>,
    /// Bytes a cancelled keyed read had already consumed, in stream order, handed to the socket's next read.
    kept: KeptBytes,
    /// Datagrams a cancelled keyed `os/recvfrom` had already consumed, each with its sender, handed to the socket's next read.
    kept_datagrams: Arc<Mutex<HashMap<i64, std::collections::VecDeque<Datagram>>>>,
    /// Each socket's reads in the order they were asked: a read starts only once the earlier ones have kept their bytes.
    reads: super::read_gate::ReadGate,
    /// Each listener's watch on the socket poller, waiting for its next connection: closing the listener forgets it.
    #[cfg(unix)]
    watches: Arc<Mutex<HashMap<i64, mio::Token>>>,
}

impl NetTable {
    pub(super) fn new(ids: IdCounter) -> Self {
        Self {
            socks: Arc::new(HandleSlab::new(ids)),
            writes: Arc::new(Mutex::new(HashMap::new())),
            kept: KeptBytes::default(),
            kept_datagrams: Arc::new(Mutex::new(HashMap::new())),
            reads: super::read_gate::ReadGate::default(),
            #[cfg(unix)]
            watches: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn keep(&self, id: i64, bytes: Vec<u8>) {
        if self.socks.with(id, |_| ()).is_none() {
            return;
        }
        self.kept.keep(id, bytes);
    }

    fn keep_datagram(&self, id: i64, datagram: (Vec<u8>, String)) {
        if self.socks.with(id, |_| ()).is_none() {
            return;
        }
        self.kept_datagrams.lock().entry(id).or_default().push_back(datagram);
    }

    fn take_kept_datagram(&self, id: i64) -> Option<(Vec<u8>, String)> {
        let mut kept = self.kept_datagrams.lock();
        let held = kept.get_mut(&id)?;
        let datagram = held.pop_front();
        if held.is_empty() {
            kept.remove(&id);
        }
        datagram
    }

    #[cfg(test)]
    fn has_kept_datagram(&self, id: i64) -> bool {
        self.kept_datagrams.lock().contains_key(&id)
    }

    pub(super) fn clear(&self) {
        self.socks.clear();
        let queues = std::mem::take(&mut *self.writes.lock());
        drop(queues);
        self.kept.clear();
        self.kept_datagrams.lock().clear();
        #[cfg(unix)]
        self.forget_watches(None);
    }

    /// Forget the poller watch of listener `id`, or of every listener, once the listener has left the table: its job
    /// runs here, finds the listener gone and ends its stream, freeing its key.
    #[cfg(unix)]
    fn forget_watches(&self, id: Option<i64>) {
        let forgotten: Vec<mio::Token> = match id {
            Some(id) => self.watches.lock().remove(&id).into_iter().collect(),
            None => self.watches.lock().drain().map(|(_, token)| token).collect(),
        };
        if let Some(poll) = super::net_poll::NetPoll::shared() {
            for job in forgotten.into_iter().filter_map(|token| poll.forget(token)) {
                job(None);
            }
        }
    }

    fn queue(&self, id: i64) -> Arc<WriteQueue> {
        Arc::clone(self.writes.lock().entry(id).or_default())
    }
}

type WriteJob = Box<dyn FnOnce() + Send + 'static>;

#[derive(Default)]
struct WriteState {
    jobs: std::collections::VecDeque<(u64, WriteJob)>,
    /// The number the next queued job takes, naming it for a withdrawal.
    next: u64,
    /// A thread is running the queue's jobs now.
    running: bool,
}

impl WriteState {
    fn push(&mut self, job: WriteJob) -> u64 {
        let id = self.next;
        self.next += 1;
        self.jobs.push_back((id, job));
        id
    }
}

/// One socket's writes (or one native client's gpu asks), run one at a time in the order they were queued, each with its
/// completion's delivery, by whichever thread drains the queue: a sender queues its job when it asks, so no job ever waits
/// on one that has not started (EXEC-CONC-3, P-058 W19b-2: no pool job waits on another).
#[derive(Default)]
pub(crate) struct WriteQueue {
    state: Mutex<WriteState>,
    drained: Condvar,
}

impl WriteQueue {
    /// Run queued jobs until none is left, then give the queue up.
    fn drain(&self) {
        loop {
            let job = {
                let mut state = self.state.lock();
                match state.jobs.pop_front() {
                    Some((_, job)) => job,
                    None => {
                        state.running = false;
                        self.drained.notify_all();
                        return;
                    }
                }
            };
            job();
            self.drained.notify_all();
        }
    }

    /// Queue `job` and see that the queue runs: unless a thread runs it now, `submit` takes a runner of this job's own, so
    /// no write rests on another's scheduling. A job `submit` refused leaves the queue, never to run.
    pub(crate) fn queue_later(self: &Arc<Self>, submit: impl FnOnce(WriteJob) -> io::Result<()>, job: WriteJob) -> io::Result<()> {
        let mut state = self.state.lock();
        let id = state.push(job);
        if state.running {
            return Ok(());
        }
        drop(state);
        let queue = Arc::clone(self);
        let Err(error) = submit(Box::new(move || {
            let mut state = queue.state.lock();
            if state.running {
                return;
            }
            state.running = true;
            drop(state);
            queue.drain();
        })) else {
            return Ok(());
        };
        let withdrawn = {
            let mut state = self.state.lock();
            state.jobs.iter().position(|(queued, _)| *queued == id).and_then(|at| state.jobs.remove(at))
        };
        // Gone already: a thread running the queue took it, and it is being written.
        match withdrawn {
            Some(unwritten) => {
                drop(unwritten);
                Err(error)
            }
            None => Ok(()),
        }
    }

    /// Queue `job` and wait until it has run: this thread runs the queue itself unless another thread is running it now.
    fn queue_now(&self, job: WriteJob) {
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mark = Arc::clone(&done);
        let mut state = self.state.lock();
        state.push(Box::new(move || {
            job();
            mark.store(true, std::sync::atomic::Ordering::SeqCst);
        }));
        loop {
            if done.load(std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            if !state.running {
                state.running = true;
                drop(state);
                self.drain();
                return;
            }
            self.drained.wait(&mut state);
        }
    }
}

pub(super) fn err(op: OsOp, kind: OsErrorKind, what: impl std::fmt::Display) -> OsError {
    OsError::new(kind, format!("{}: {what}", op.name()))
}

pub(super) fn io_error(op: OsOp, e: &io::Error) -> OsError {
    use io::ErrorKind as K;
    let kind = match e.kind() {
        K::NotFound => OsErrorKind::NotFound,
        K::PermissionDenied => OsErrorKind::Denied,
        K::TimedOut | K::WouldBlock => OsErrorKind::Timeout,
        K::ConnectionReset | K::ConnectionAborted | K::BrokenPipe | K::NotConnected => {
            OsErrorKind::Closed
        }
        K::AddrInUse | K::AlreadyExists => OsErrorKind::Exists,
        K::InvalidInput | K::InvalidData => OsErrorKind::Invalid,
        _ => OsErrorKind::Io,
    };
    err(op, kind, e)
}

pub(super) fn object<const N: usize>(pairs: [(&str, Value); N]) -> Value {
    let mut map = ValueMap::default();
    for (key, value) in pairs {
        map.insert(key.to_string().into(), value);
    }
    Value::object(map)
}

fn count(n: usize) -> Value {
    Value::Number(n as f64)
}

fn host_arg(args: &[Value], i: usize, op: OsOp) -> Result<String, OsError> {
    let text = arg_str(args, i, op)?
        .trim_start_matches('[')
        .trim_end_matches(']');
    if text.is_empty() {
        return Err(err(op, OsErrorKind::Invalid, "the host is empty"));
    }
    Ok(text.to_string())
}

fn port_arg(args: &[Value], i: usize, op: OsOp) -> Result<u16, OsError> {
    let n = arg_i64(args, i, op)?;
    u16::try_from(n).map_err(|_| err(op, OsErrorKind::Invalid, "the port must be 0 to 65535"))
}

fn count_arg(args: &[Value], i: usize, op: OsOp) -> Result<usize, OsError> {
    let n = arg_i64(args, i, op)?;
    usize::try_from(n).map_err(|_| err(op, OsErrorKind::Invalid, "the count must not be negative"))
}

fn check_grant(
    host: &OsHost<'_>,
    op: OsOp,
    name: &str,
    port: u16,
    kind: NetKind,
) -> Result<(), OsError> {
    if host.grants.net_allows(name, port, kind) {
        Ok(())
    } else {
        Err(denied(op, &format!("{name}:{port} is not granted")))
    }
}

fn resolve(op: OsOp, name: &str, port: u16) -> Result<Vec<SocketAddr>, OsError> {
    let addrs: Vec<SocketAddr> = (name, port)
        .to_socket_addrs()
        .map_err(|e| {
            err(
                op,
                OsErrorKind::NotFound,
                format!("{name} did not resolve: {e}"),
            )
        })?
        .collect();
    if addrs.is_empty() {
        return Err(err(
            op,
            OsErrorKind::NotFound,
            format!("{name} has no addresses"),
        ));
    }
    Ok(addrs)
}

/// The addresses an outbound destination may be reached at: an IP literal as written, a name only when every
/// address it resolves to is public.
pub(crate) fn outbound(op: OsOp, name: &str, port: u16) -> Result<Vec<SocketAddr>, OsError> {
    if let Ok(ip) = name.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let addrs = resolve(op, name, port)?;
    match addrs.iter().find(|a| !is_public_address(a.ip())) {
        Some(a) => Err(denied(
            op,
            &format!("{name} resolves to {}, not a public address", a.ip()),
        )),
        None => Ok(addrs),
    }
}

fn set_timeouts(
    op: OsOp,
    read: impl Fn(Option<Duration>) -> io::Result<()>,
    write: impl Fn(Option<Duration>) -> io::Result<()>,
) -> Result<(), OsError> {
    read(Some(IO_TIMEOUT)).map_err(|e| io_error(op, &e))?;
    write(Some(IO_TIMEOUT)).map_err(|e| io_error(op, &e))
}

fn set_stream_timeouts(op: OsOp, stream: &TcpStream) -> Result<(), OsError> {
    stream
        .set_read_timeout(None)
        .map_err(|e| io_error(op, &e))?;
    stream
        .set_write_timeout(Some(IO_TIMEOUT))
        .map_err(|e| io_error(op, &e))
}

fn stream_of(table: &HandleSlab<SockEntry>, id: i64, op: OsOp) -> Result<TcpStream, OsError> {
    match table.with(id, |entry| match entry {
        SockEntry::Stream(s) => s.try_clone().map_err(|e| io_error(op, &e)),
        _ => Err(err(
            op,
            OsErrorKind::Invalid,
            "not a connected stream socket",
        )),
    }) {
        Some(result) => result,
        None => Err(err(op, OsErrorKind::Closed, "not an open socket")),
    }
}

fn datagram_of(table: &HandleSlab<SockEntry>, id: i64, op: OsOp) -> Result<UdpSocket, OsError> {
    match table.with(id, |entry| match entry {
        SockEntry::Datagram(s) => s.try_clone().map_err(|e| io_error(op, &e)),
        _ => Err(err(op, OsErrorKind::Invalid, "not a datagram socket")),
    }) {
        Some(result) => result,
        None => Err(err(op, OsErrorKind::Closed, "not an open socket")),
    }
}

fn tcp_connect(args: &[Value], host: &OsHost<'_>) -> Result<Value, OsError> {
    let op = OsOp::TcpConnect;
    let name = host_arg(args, 0, op)?;
    let port = port_arg(args, 1, op)?;
    check_grant(host, op, &name, port, NetKind::Tcp)?;
    let mut last = None;
    for addr in outbound(op, &name, port)? {
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(stream) => {
                set_stream_timeouts(op, &stream)?;
                let id = host.handles.net.socks.insert(SockEntry::Stream(stream));
                return Ok(object([("sock", Value::Number(id as f64))]));
            }
            Err(e) => last = Some(e),
        }
    }
    Err(last.map_or_else(
        || err(op, OsErrorKind::Io, "no address to connect to"),
        |e| io_error(op, &e),
    ))
}

fn write_all(mut stream: TcpStream, data: &[u8]) -> Result<Value, OsError> {
    stream.write_all(data).map_err(|e| io_error(OsOp::Send, &e))?;
    Ok(object([("bytes", count(data.len()))]))
}

fn send(args: &[Value], host: &OsHost<'_>) -> Result<Value, OsError> {
    let op = OsOp::Send;
    let id = arg_i64(args, 0, op)?;
    let data = arg_bytes(args, 1, op)?;
    let stream = stream_of(&host.handles.net.socks, id, op)?;
    let (tx, rx) = std::sync::mpsc::channel();
    host.handles.net.queue(id).queue_now(Box::new(move || {
        let _ = tx.send(write_all(stream, &data));
    }));
    rx.recv().unwrap_or_else(|_| Err(err(op, OsErrorKind::Crashed, "the write ended without an answer")))
}

/// `os/send` under a completion route: the write is queued on its socket after every earlier send and runs on a pool
/// thread, with its completion delivered before the next write runs, so completions follow the write order; the call
/// returns at once, so a peer that stops reading holds the write, not the dispatch.
pub(super) fn send_later(args: &[Value], key: &str, site: &CallSite, host: &OsHost<'_>) -> Result<(), OsError> {
    send_to(args, Keyed { key, site }, host)
}

pub(super) fn send_to<R: AnswerTarget>(args: &[Value], target: R, host: &OsHost<'_>) -> R::Started {
    let op = OsOp::Send;
    let asked = || -> Result<_, OsError> {
        let id = arg_i64(args, 0, op)?;
        let data = arg_bytes(args, 1, op)?;
        Ok((id, data, stream_of(&host.handles.net.socks, id, op)?))
    };
    let (id, data, stream) = match asked() {
        Ok(asked) => asked,
        Err(error) => return target.refused(error),
    };
    let queue = host.handles.net.queue(id);
    let owner = Arc::as_ptr(&host.handles.completions) as usize;
    target.run(
        op,
        &host.handles.completions,
        move |job| queue.queue_later(|runner| workers::Workers::shared().submit_for(owner, runner), Box::new(move || job(None))),
        move || (write_all(stream, &data), ()),
        |()| {},
    )
}

fn recv_on(mut stream: TcpStream, want: usize) -> (Result<Value, OsError>, Vec<u8>) {
    let mut buf = vec![0u8; want];
    match stream.read(&mut buf) {
        Ok(read) => {
            buf.truncate(read);
            (recv_reply(&buf, want), buf)
        }
        Err(e) => (Err(io_error(OsOp::Recv, &e)), Vec::new()),
    }
}

fn recv_reply(data: &[u8], want: usize) -> Result<Value, OsError> {
    Ok(object([
        ("data", bytes_value(data)),
        ("eof", Value::Bool(data.is_empty() && want > 0)),
    ]))
}

/// The bytes a cancelled read left with the socket come first; the stream is read only when none are kept.
fn recv_from(net: &NetTable, id: i64, stream: TcpStream, want: usize) -> (Result<Value, OsError>, Vec<u8>) {
    match net.kept.take(id, want) {
        Some(bytes) => (recv_reply(&bytes, want), bytes),
        None => recv_on(stream, want),
    }
}

fn recv(args: &[Value], host: &OsHost<'_>) -> Result<Value, OsError> {
    let op = OsOp::Recv;
    let id = arg_i64(args, 0, op)?;
    let want = count_arg(args, 1, op)?.min(MAX_RECV);
    let turn = host.handles.net.reads.ticket(id);
    turn.block_for_turn();
    recv_from(&host.handles.net, id, stream_of(&host.handles.net.socks, id, op)?, want).0
}

pub(super) fn later_error(op: OsOp, error: RunLaterError, key: &str) -> OsError {
    match error {
        RunLaterError::KeyPending => err(op, OsErrorKind::Invalid, format!("key {key} already has a completion pending")),
        RunLaterError::Spawn(e) => io_error(op, &e),
    }
}

/// `os/recv` under a completion route: the call returns at once, and the read waits on the host's socket poller (unix)
/// until the socket is readable, then runs on a worker.
pub(super) fn recv_later(args: &[Value], key: &str, site: &CallSite, host: &OsHost<'_>) -> Result<(), OsError> {
    recv_to(args, Keyed { key, site }, host)
}

pub(super) fn recv_to<R: AnswerTarget>(args: &[Value], target: R, host: &OsHost<'_>) -> R::Started {
    let op = OsOp::Recv;
    let asked = || -> Result<_, OsError> {
        let id = arg_i64(args, 0, op)?;
        let want = count_arg(args, 1, op)?.min(MAX_RECV);
        Ok((id, want, stream_of(&host.handles.net.socks, id, op)?))
    };
    let (id, want, stream) = match asked() {
        Ok(asked) => asked,
        Err(error) => return target.refused(error),
    };
    let (net, kept_net) = (host.handles.net.clone(), host.handles.net.clone());
    #[cfg(unix)]
    let (turn, behind_a_read) = net.reads.ticket_behind(id);
    #[cfg(not(unix))]
    let turn = net.reads.ticket(id);
    #[cfg(unix)]
    let owner = Arc::as_ptr(&host.handles.completions) as usize;
    #[cfg(unix)]
    if !behind_a_read && !net.kept.holds(id) {
        if let (Some(poll), Ok(watched)) = (super::net_poll::NetPoll::shared(), stream.try_clone()) {
            return target.run(
                op,
                &host.handles.completions,
                |job| poll.when_readable_for(owner, watched, job).map(|_| ()),
                move || {
                    let (outcome, bytes) = recv_from(&net, id, stream, want);
                    (outcome, (bytes, turn))
                },
                move |(bytes, _turn)| kept_net.keep(id, bytes),
            );
        }
    }
    let start = turn.start_for(Arc::as_ptr(&host.handles.completions) as usize);
    target.run(
        op,
        &host.handles.completions,
        move |job| start.submit(job),
        move || {
            let (outcome, bytes) = recv_from(&net, id, stream, want);
            (outcome, (bytes, turn))
        },
        move |(bytes, _turn)| kept_net.keep(id, bytes),
    )
}

fn udp_bind(args: &[Value], host: &OsHost<'_>) -> Result<Value, OsError> {
    let op = OsOp::UdpBind;
    let name = host_arg(args, 0, op)?;
    let port = port_arg(args, 1, op)?;
    check_grant(host, op, &name, port, NetKind::Udp)?;
    let addrs = resolve(op, &name, port)?;
    let socket = UdpSocket::bind(addrs.as_slice()).map_err(|e| io_error(op, &e))?;
    set_timeouts(
        op,
        |t| socket.set_read_timeout(t),
        |t| socket.set_write_timeout(t),
    )?;
    let id = host.handles.net.socks.insert(SockEntry::Datagram(socket));
    Ok(object([("sock", Value::Number(id as f64))]))
}

fn sendto(args: &[Value], host: &OsHost<'_>) -> Result<Value, OsError> {
    let op = OsOp::Sendto;
    let id = arg_i64(args, 0, op)?;
    let data = arg_bytes(args, 1, op)?;
    let name = host_arg(args, 2, op)?;
    let port = port_arg(args, 3, op)?;
    check_grant(host, op, &name, port, NetKind::Udp)?;
    let socket = datagram_of(&host.handles.net.socks, id, op)?;
    let mut last = None;
    for addr in outbound(op, &name, port)? {
        match socket.send_to(&data, addr) {
            Ok(sent) => return Ok(object([("bytes", count(sent))])),
            Err(e) => last = Some(e),
        }
    }
    Err(last.map_or_else(
        || err(op, OsErrorKind::Io, "no address to send to"),
        |e| io_error(op, &e),
    ))
}

fn recvfrom_reply(data: &[u8], peer: String) -> Result<Value, OsError> {
    Ok(object([("data", bytes_value(data)), ("peer", Value::string(peer))]))
}

type Datagram = (Vec<u8>, String);

fn recvfrom_on(socket: UdpSocket, want: usize) -> (Result<Value, OsError>, Option<Datagram>) {
    let mut buf = vec![0u8; want];
    match socket.recv_from(&mut buf) {
        Ok((read, peer)) => {
            buf.truncate(read);
            let peer = peer.to_string();
            (recvfrom_reply(&buf, peer.clone()), Some((buf, peer)))
        }
        Err(e) => (Err(io_error(OsOp::Recvfrom, &e)), None),
    }
}

/// The datagram a cancelled read left with the socket comes first, cut to `want` as a read would cut it.
fn recvfrom_from(net: &NetTable, id: i64, socket: UdpSocket, want: usize) -> (Result<Value, OsError>, Option<Datagram>) {
    match net.take_kept_datagram(id) {
        Some((mut data, peer)) => {
            data.truncate(want);
            (recvfrom_reply(&data, peer.clone()), Some((data, peer)))
        }
        None => recvfrom_on(socket, want),
    }
}

fn recvfrom(args: &[Value], host: &OsHost<'_>) -> Result<Value, OsError> {
    let op = OsOp::Recvfrom;
    let id = arg_i64(args, 0, op)?;
    let want = count_arg(args, 1, op)?.min(MAX_RECV).min(MAX_DATAGRAM);
    let turn = host.handles.net.reads.ticket(id);
    turn.block_for_turn();
    recvfrom_from(&host.handles.net, id, datagram_of(&host.handles.net.socks, id, op)?, want).0
}

/// `os/recvfrom` under a completion route, as [`recv_later`].
pub(super) fn recvfrom_later(args: &[Value], key: &str, site: &CallSite, host: &OsHost<'_>) -> Result<(), OsError> {
    recvfrom_to(args, Keyed { key, site }, host)
}

pub(super) fn recvfrom_to<R: AnswerTarget>(args: &[Value], target: R, host: &OsHost<'_>) -> R::Started {
    let op = OsOp::Recvfrom;
    let asked = || -> Result<_, OsError> {
        let id = arg_i64(args, 0, op)?;
        let want = count_arg(args, 1, op)?.min(MAX_RECV).min(MAX_DATAGRAM);
        Ok((id, want, datagram_of(&host.handles.net.socks, id, op)?))
    };
    let (id, want, socket) = match asked() {
        Ok(asked) => asked,
        Err(error) => return target.refused(error),
    };
    let (net, kept_net) = (host.handles.net.clone(), host.handles.net.clone());
    let turn = net.reads.ticket(id);
    let start = turn.start_for(Arc::as_ptr(&host.handles.completions) as usize);
    target.run(
        op,
        &host.handles.completions,
        move |job| start.submit(job),
        move || {
            let (outcome, datagram) = recvfrom_from(&net, id, socket, want);
            (outcome, (datagram, turn))
        },
        move |(datagram, _turn)| {
            if let Some(datagram) = datagram {
                kept_net.keep_datagram(id, datagram);
            }
        },
    )
}

/// What an accept loop does with each ready connection; `false` ends the stream.
pub(super) type OnAccept =
    fn(TcpStream, SocketAddr, &Arc<HandleSlab<SockEntry>>, &Arc<Completions>, &str, &CallSite, u64) -> bool;

/// `os/tcp-listen`: bind, answer `{ sock, address, port }`, and accept on a thread of its own. Each connection is
/// added to the socket table and delivered as `{ sock, peer }` on the `onMessage` route. Cancelling the key or
/// closing the listener ends the stream; an accept error ends it on the failure route.
fn tcp_listen(
    args: &[Value],
    key: Option<&str>,
    site: Option<&CallSite>,
    host: &OsHost<'_>,
) -> Result<Value, OsError> {
    listen(OsOp::TcpListen, NetKind::Listen, deliver_connection, args, key, site, host)
}

fn deliver_connection(
    stream: TcpStream,
    peer: SocketAddr,
    socks: &Arc<HandleSlab<SockEntry>>,
    completions: &Arc<Completions>,
    key: &str,
    site: &CallSite,
    lease: u64,
) -> bool {
    let conn = socks.insert(SockEntry::Stream(stream));
    let event = object([
        ("sock", Value::Number(conn as f64)),
        ("peer", Value::string(peer.to_string())),
    ]);
    if completions.message(key, lease, site, event, super::completion::Taken::unawaited()) {
        return true;
    }
    socks.remove(conn);
    false
}

/// The keyed listening stream of `os/tcp-listen`; `on_accept` takes each connection.
pub(super) fn listen(
    op: OsOp,
    kind: NetKind,
    on_accept: OnAccept,
    args: &[Value],
    key: Option<&str>,
    site: Option<&CallSite>,
    host: &OsHost<'_>,
) -> Result<Value, OsError> {
    let name = host_arg(args, 0, op)?;
    let port = port_arg(args, 1, op)?;
    let (Some(key), Some(site)) = (key, site) else {
        return Err(err(op, OsErrorKind::Invalid, "a stream needs a key and a call site"));
    };
    let completions = host.handles.completions.clone();
    if completions.sink().is_none() {
        return Err(err(op, OsErrorKind::Unsupported, "this host has no completion sink to stream to"));
    }
    check_grant(host, op, &name, port, kind)?;
    let addrs = resolve(op, &name, port)?;
    raise_open_file_limit();
    let listener = TcpListener::bind(addrs.as_slice()).map_err(|e| io_error(op, &e))?;
    crate::memory_release::note_serving();
    let local = listener.local_addr().map_err(|e| io_error(op, &e))?;
    listener.set_nonblocking(true).map_err(|e| io_error(op, &e))?;
    let Some(lease) = completions.begin_lease(key) else {
        return Err(err(op, OsErrorKind::Invalid, format!("key {key} already has a stream open")));
    };
    let socks = host.handles.net.socks.clone();
    let id = socks.insert(SockEntry::Listener(listener));
    #[cfg(unix)]
    if let Some(poll) = super::net_poll::NetPoll::shared() {
        let listening = Arc::new(Listening { op, id, net: host.handles.net.clone(), completions: completions.clone(), key: key.to_string(), site: site.clone(), on_accept, lease, poll: Arc::clone(poll) });
        if let Err(e) = listening.arm() {
            completions.cancel_current(key, lease);
            socks.remove(id);
            return Err(io_error(op, &e));
        }
        return Ok(object([
            ("sock", Value::Number(id as f64)),
            ("address", Value::string(local.ip().to_string())),
            ("port", count(usize::from(local.port()))),
        ]));
    }
    let (owned_key, owned_site) = (key.to_string(), site.clone());
    let thread_name = format!("os-listen-{key}");
    let gave_up = {
        let (completions, key, site) = (completions.clone(), owned_key.clone(), owned_site.clone());
        move || {
            if completions.claim_current(&key, lease) {
                completions.deliver(&key, &site, Err(err(op, OsErrorKind::Crashed, "the listener's accept loop crashed too often and was given up on")));
            }
        }
    };
    #[allow(clippy::disallowed_methods)] // a listener's accept loop: host I/O, never a kernel step
    let started = super::supervise::spawn(thread_name, {
        let (completions, socks) = (completions.clone(), socks.clone());
        move || accept_loop(op, id, &socks, &completions, ListenStream { key: &owned_key, site: &owned_site, lease }, on_accept)
    }, gave_up);
    if let Err(e) = started {
        completions.cancel_current(key, lease);
        socks.remove(id);
        return Err(io_error(op, &e));
    }
    Ok(object([
        ("sock", Value::Number(id as f64)),
        ("address", Value::string(local.ip().to_string())),
        ("port", count(usize::from(local.port()))),
    ]))
}

/// A listener waiting on the socket poller for its next connection (unix): no thread is held while none is waiting. Each
/// time the listener is readable a worker accepts every waiting connection, then watches it again (P-058 W19b-2).
#[cfg(unix)]
struct Listening {
    op: OsOp,
    id: i64,
    net: NetTable,
    completions: Arc<Completions>,
    key: String,
    site: CallSite,
    on_accept: OnAccept,
    lease: u64,
    poll: Arc<super::net_poll::NetPoll>,
}

#[cfg(unix)]
impl Listening {
    /// Watch the listener the table holds for its next connection; under the table's lock, so a close either runs
    /// before (nothing is watched) or after (the watch is recorded, and the close forgets it).
    fn arm(self: &Arc<Self>) -> io::Result<()> {
        let armed = self.net.socks.with(self.id, |entry| {
            let SockEntry::Listener(listener) = entry else { return Ok(()) };
            let watched = listener.try_clone()?;
            let next = Arc::clone(self);
            let token = self.poll.when_readable_for(Arc::as_ptr(&self.completions) as usize, watched, workers::job(move || next.accept_ready()))?;
            self.net.watches.lock().insert(self.id, token);
            Ok(())
        });
        armed.unwrap_or(Ok(()))
    }

    /// Accept every waiting connection, then watch again; a panic in `on_accept` is logged and the listener keeps
    /// listening.
    fn accept_ready(self: Arc<Self>) {
        let (op, key, site, lease) = (self.op, self.key.as_str(), &self.site, self.lease);
        let completions = &self.completions;
        loop {
            if !completions.is_current(key, lease) {
                return;
            }
            let accepted = self.net.socks.with(self.id, |entry| match entry {
                SockEntry::Listener(listener) => Some(listener.accept()),
                _ => None,
            });
            let Some(Some(accepted)) = accepted else {
                completions.cancel_current(key, lease);
                return;
            };
            match accepted {
                Ok((stream, peer)) => {
                    let ready = stream.set_nonblocking(false).map_err(|e| io_error(op, &e)).and_then(|()| set_stream_timeouts(op, &stream));
                    if let Err(error) = ready {
                        tracing::warn!(key, %peer, error = %error.message, "an accepted connection could not be set up; it is dropped and the listener keeps listening");
                        continue;
                    }
                    let on_accept = self.on_accept;
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| on_accept(stream, peer, &self.net.socks, completions, key, site, lease))) {
                        Ok(true) => {}
                        Ok(false) => return,
                        Err(panic) => {
                            let why = panic.downcast_ref::<&str>().map(|text| text.to_string()).or_else(|| panic.downcast_ref::<String>().cloned()).unwrap_or_default();
                            tracing::error!(key, %peer, %why, "a listener's accept crashed; the connection is dropped and the listener keeps listening");
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if accept_error_is_transient(&e) => {
                    tracing::warn!(key, error = %e, "accept failed for want of a resource; the listener keeps listening");
                    std::thread::sleep(ACCEPT_BACKOFF);
                    break;
                }
                Err(e) => {
                    if completions.claim_current(key, lease) {
                        completions.deliver(key, site, Err(io_error(op, &e)));
                    }
                    return;
                }
            }
        }
        if let Err(e) = self.arm() {
            if completions.claim_current(key, lease) {
                completions.deliver(key, site, Err(io_error(op, &e)));
            }
        }
    }
}

/// The keyed stream a listener delivers on.
#[derive(Clone, Copy)]
struct ListenStream<'a> {
    key: &'a str,
    site: &'a CallSite,
    lease: u64,
}

/// Accepts on the listener the table holds, so closing the handle stops listening at once (a host with no socket
/// poller). It runs supervised: a panic in `on_accept` restarts the loop on the same listener and lease.
fn accept_loop(
    op: OsOp,
    id: i64,
    socks: &Arc<HandleSlab<SockEntry>>,
    completions: &Arc<Completions>,
    stream: ListenStream<'_>,
    on_accept: OnAccept,
) -> super::supervise::Exit {
    let ListenStream { key, site, lease } = stream;
    loop {
        if !completions.is_current(key, lease) {
            return super::supervise::Exit::Done;
        }
        let accepted = socks.with(id, |entry| match entry {
            SockEntry::Listener(listener) => Some(listener.accept()),
            _ => None,
        });
        let Some(Some(accepted)) = accepted else {
            completions.cancel_current(key, lease);
            return super::supervise::Exit::Done;
        };
        match accepted {
            Ok((stream, peer)) => {
                let ready = stream
                    .set_nonblocking(false)
                    .map_err(|e| io_error(op, &e))
                    .and_then(|()| set_stream_timeouts(op, &stream));
                if let Err(error) = ready {
                    tracing::warn!(key, %peer, error = %error.message, "an accepted connection could not be set up; it is dropped and the listener keeps listening");
                    continue;
                }
                if !on_accept(stream, peer, socks, completions, key, site, lease) {
                    return super::supervise::Exit::Done;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::Interrupted => {
                std::thread::sleep(ACCEPT_POLL);
            }
            Err(e) if accept_error_is_transient(&e) => {
                tracing::warn!(key, error = %e, "accept failed for want of a resource; the listener keeps listening");
                std::thread::sleep(ACCEPT_BACKOFF);
            }
            Err(e) => {
                if completions.claim_current(key, lease) {
                    completions.deliver(key, site, Err(io_error(op, &e)));
                }
                return super::supervise::Exit::Done;
            }
        }
    }
}

fn dns_resolve(args: &[Value], host: &OsHost<'_>) -> Result<Value, OsError> {
    let op = OsOp::DnsResolve;
    let name = host_arg(args, 0, op)?;
    let family = match arg_opt(args, 1) {
        None => None,
        Some(_) => match arg_i64(args, 1, op)? {
            f @ (4 | 6) => Some(f),
            _ => return Err(err(op, OsErrorKind::Invalid, "the family must be 4 or 6")),
        },
    };
    if !(host.grants.net_allows(&name, 0, NetKind::Tcp)
        || host.grants.net_allows(&name, 0, NetKind::Udp))
    {
        return Err(denied(op, &format!("{name}:0 is not granted")));
    }
    let mut seen: Vec<IpAddr> = Vec::new();
    for addr in resolve(op, &name, 0)? {
        let ip = addr.ip();
        let wanted = match family {
            Some(4) => ip.is_ipv4(),
            Some(_) => ip.is_ipv6(),
            None => true,
        };
        if wanted && !seen.contains(&ip) {
            seen.push(ip);
        }
    }
    if seen.is_empty() {
        return Err(err(
            op,
            OsErrorKind::NotFound,
            format!("{name} has no address of that family"),
        ));
    }
    let addresses = seen
        .iter()
        .map(|ip| Value::string(ip.to_string()))
        .collect();
    Ok(object([("addresses", Value::Array(addresses))]))
}

fn shutdown(args: &[Value], host: &OsHost<'_>) -> Result<Value, OsError> {
    let op = OsOp::Shutdown;
    let id = arg_i64(args, 0, op)?;
    let stream = stream_of(&host.handles.net.socks, id, op)?;
    stream
        .shutdown(Shutdown::Both)
        .map_err(|e| io_error(op, &e))?;
    Ok(object([]))
}

/// `None` when `id` is not a socket, so the caller answers `closed`.
pub(super) fn close(args: &[Value], table: &NetTable) -> Option<Result<Value, OsError>> {
    let id = match arg_i64(args, 0, OsOp::Close) {
        Ok(id) => id,
        Err(e) => return Some(Err(e)),
    };
    let queue = table.writes.lock().remove(&id);
    drop(queue);
    table.kept.remove(id);
    table.kept_datagrams.lock().remove(&id);
    let removed = table.socks.remove(id);
    #[cfg(unix)]
    table.forget_watches(Some(id));
    removed.map(|entry| {
        // A keyed read pending on this socket holds a duplicate of it; shutting down ends the connection for both.
        if let SockEntry::Stream(stream) = entry {
            let _ = stream.shutdown(Shutdown::Both);
        }
        Ok(object([]))
    })
}

pub(super) fn answer(
    op: OsOp,
    args: &[Value],
    key: Option<&str>,
    site: Option<&CallSite>,
    host: &OsHost<'_>,
) -> Option<Result<Value, OsError>> {
    Some(match op {
        OsOp::TcpConnect => tcp_connect(args, host),
        OsOp::TcpListen => tcp_listen(args, key, site, host),
        OsOp::Send => send(args, host),
        OsOp::Recv => recv(args, host),
        OsOp::UdpBind => udp_bind(args, host),
        OsOp::Sendto => sendto(args, host),
        OsOp::Recvfrom => recvfrom(args, host),
        OsOp::DnsResolve => dns_resolve(args, host),
        OsOp::Shutdown => shutdown(args, host),
        OsOp::Close => return close(args, &host.handles.net),
        OsOp::TlsUpgrade => Err(err(
            op,
            OsErrorKind::Unsupported,
            "a kernel op: the kernel owns TLS and a host implements none",
        )),
        OsOp::WatchPort => Err(err(
            op,
            OsErrorKind::Unsupported,
            "streaming host not implemented",
        )),
        OsOp::Fetch => Err(err(
            op,
            OsErrorKind::Unsupported,
            "a browser host performs a fetch; this host speaks the protocol over os/tcp-connect and os/tls-upgrade",
        )),
        _ => return None,
    })
}

#[cfg(test)]
mod tests;

/// An accept that failed for want of a resource, or for a peer that left before it was taken, is transient: the
/// listener waits and accepts again, as Erlang's and Go's acceptors do. Any other failure ends the listen stream.
fn accept_error_is_transient(e: &io::Error) -> bool {
    if matches!(e.kind(), io::ErrorKind::ConnectionAborted | io::ErrorKind::ConnectionReset | io::ErrorKind::OutOfMemory) {
        return true;
    }
    #[cfg(unix)]
    {
        matches!(e.raw_os_error(), Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM | libc::EPROTO | libc::EPERM))
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Raise this process's soft open-file limit to its hard limit, once, before the first listener: a server holds one
/// descriptor per connection, and the usual soft default (1024) caps it far below what the machine allows.
fn raise_open_file_limit() {
    #[cfg(unix)]
    {
        static RAISED: std::sync::Once = std::sync::Once::new();
        RAISED.call_once(|| {
            let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
            // SAFETY: getrlimit/setrlimit read and write the one struct passed, which lives for the call.
            unsafe {
                if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 && limit.rlim_cur < limit.rlim_max {
                    let wanted = libc::rlimit { rlim_cur: limit.rlim_max, rlim_max: limit.rlim_max };
                    if libc::setrlimit(libc::RLIMIT_NOFILE, &wanted) != 0 {
                        tracing::warn!(soft = limit.rlim_cur, hard = limit.rlim_max, "could not raise the open-file limit");
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod accept_tests {
    use super::*;

    static CRASHED_ONCE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    fn crashes_on_the_first_connection(
        stream: TcpStream,
        peer: SocketAddr,
        socks: &Arc<HandleSlab<SockEntry>>,
        completions: &Arc<Completions>,
        key: &str,
        site: &CallSite,
        lease: u64,
    ) -> bool {
        if !CRASHED_ONCE.swap(true, std::sync::atomic::Ordering::SeqCst) {
            panic!("an injected accept crash");
        }
        deliver_connection(stream, peer, socks, completions, key, site, lease)
    }

    // P-058 W19b-2: a listener waits on the socket poller and holds no thread; a panic in `on_accept` drops that one
    // connection and the listener accepts the next. Closing it ends the stream and frees its key.
    #[test]
    fn a_listener_whose_on_accept_panics_accepts_the_next_connection_and_holds_no_thread() {
        use super::super::completion::OsCompletionSink;
        use super::super::supervise::thread_named;
        use orbital_core_base::os_grants::{NetGrant, OsGrants};
        use std::sync::mpsc;
        use std::time::Instant;
        struct Accepted(std::sync::Mutex<mpsc::Sender<Result<Value, OsError>>>);
        impl OsCompletionSink for Accepted {
            fn complete(&self, _: &CallSite, _: &str, outcome: Result<Value, OsError>) {
                let _ = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).send(outcome);
            }
        }
        let handles = super::super::OsHandles::default();
        let (tx, rx) = mpsc::channel();
        handles.completions.set_sink(Arc::new(Accepted(std::sync::Mutex::new(tx))));
        let grants = OsGrants { net: vec![NetGrant { target: "127.0.0.1:0".to_string(), kinds: vec![NetKind::Listen] }], ..OsGrants::default() };
        let host = OsHost { grants: &grants, handles: &handles, secrets: None };
        let site = CallSite {
            orbital: None,
            trait_name: "T".to_string(),
            follow_on: false,
            entity_id: "singleton".to_string(),
            emit: crate::resumable::CallRoutes { on_message: Some("ACCEPTED".to_string()), failure: Some("FAILED".to_string()), ..crate::resumable::CallRoutes::default() },
        };
        let key = "accept-crash-once";
        let name = format!("os-listen-{key}");
        let bound = listen(OsOp::TcpListen, NetKind::Listen, crashes_on_the_first_connection, &[Value::string("127.0.0.1".to_string()), Value::Number(0.0)], Some(key), Some(&site), &host)
            .expect("listening");
        let field = |name: &str| match bound.as_object().and_then(|m| m.get(name)) {
            Some(Value::Number(n)) => *n as i64,
            other => panic!("{name}: {other:?}"),
        };
        let (listener, port) = (field("sock"), field("port") as u16);
        let _crashed = TcpStream::connect(("127.0.0.1", port)).expect("first connect");
        let _accepted = TcpStream::connect(("127.0.0.1", port)).expect("second connect");
        let delivered = rx.recv_timeout(Duration::from_secs(5)).expect("the listener accepts the next connection");
        assert!(delivered.as_ref().is_ok_and(|v| v.as_object().is_some_and(|m| m.get("sock").is_some())), "{delivered:?}");
        assert!(thread_named(&name).is_none(), "the listener holds a thread: {:?}", thread_named(&name));

        close(&[Value::Number(listener as f64)], &handles.net).expect("a socket").expect("closed");
        let deadline = Instant::now() + Duration::from_secs(5);
        while handles.completions.is_live(key) {
            assert!(Instant::now() < deadline, "the closed listener's key is freed");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(TcpStream::connect(("127.0.0.1", port)).is_err(), "control: the closed listener no longer listens");
        handles.close_all();
    }

    #[test]
    fn an_accept_that_ran_out_of_descriptors_keeps_the_listener() {
        #[cfg(unix)]
        for code in [libc::EMFILE, libc::ENFILE, libc::ENOBUFS, libc::ENOMEM] {
            assert!(accept_error_is_transient(&io::Error::from_raw_os_error(code)), "errno {code}");
        }
        assert!(accept_error_is_transient(&io::Error::from(io::ErrorKind::ConnectionAborted)));
        assert!(!accept_error_is_transient(&io::Error::from(io::ErrorKind::InvalidInput)), "a broken listener still ends");
        #[cfg(unix)]
        assert!(!accept_error_is_transient(&io::Error::from_raw_os_error(libc::EBADF)), "a closed listener still ends");
    }

    #[test]
    #[cfg(unix)]
    fn the_first_listener_raises_the_soft_open_file_limit_to_the_hard_one() {
        raise_open_file_limit();
        let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: getrlimit writes the one struct passed.
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) }, 0);
        // macOS caps the soft limit at OPEN_MAX whatever the hard limit says, so the check is that it did not stay low.
        assert!(limit.rlim_cur == limit.rlim_max || limit.rlim_cur >= 10240, "soft {} hard {}", limit.rlim_cur, limit.rlim_max);
    }
}
