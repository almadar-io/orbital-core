//! The host's one socket poller (unix): a keyed read on a socket, and a listener waiting for its next connection, waits
//! here for the socket to be readable, holding no thread, and only then runs on a worker ([`super::workers::Workers`]),
//! so an idle connection or listener costs no thread.

use super::supervise::{self, Exit};
use super::workers::{Job, Workers};
use mio::unix::SourceFd;
use mio::{Events, Interest, Poll, Registry, Token};
use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

struct Waiter {
    socket: Box<dyn AsRawFd + Send>,
    owner: usize,
    job: Job,
}

pub(crate) struct NetPoll {
    registry: Registry,
    waiting: Mutex<HashMap<Token, Waiter>>,
    next: std::sync::atomic::AtomicUsize,
    given_up: AtomicBool,
    #[cfg(test)]
    fail_polls: std::sync::atomic::AtomicUsize,
}

impl NetPoll {
    /// The process's poller, or `None` when the system refused one (each read then runs on a worker at once).
    pub(crate) fn shared() -> Option<&'static Arc<NetPoll>> {
        static SHARED: OnceLock<Option<Arc<NetPoll>>> = OnceLock::new();
        SHARED.get_or_init(|| Self::start("net-poll".to_string())).as_ref()
    }

    /// A poller on a supervised thread named `name`: a `poll` that fails restarts the loop, its registrations kept.
    fn start(name: String) -> Option<Arc<NetPoll>> {
        let mut poll = Poll::new().map_err(|error| tracing::error!(%error, "no socket poller; reads take a worker each")).ok()?;
        let registry = poll.registry().try_clone().ok()?;
        let shared = Arc::new(NetPoll {
            registry,
            waiting: Mutex::new(HashMap::new()),
            next: std::sync::atomic::AtomicUsize::new(1),
            given_up: AtomicBool::new(false),
            #[cfg(test)]
            fail_polls: std::sync::atomic::AtomicUsize::new(0),
        });
        let running = Arc::clone(&shared);
        let mut events = Events::with_capacity(256);
        let heard_by = Arc::clone(&running);
        #[allow(clippy::disallowed_methods)] // the socket poller: readiness I/O, never a kernel step
        supervise::spawn(name, move || running.run(&mut poll, &mut events), move || heard_by.give_up()).ok()?;
        Some(shared)
    }

    /// The poller crashed too often and is given up on: no watch is kept, so every read it held runs on a worker now, as
    /// a read does with no poller, and its asker hears that read's outcome rather than waiting on a poller that is gone.
    fn give_up(&self) {
        let held: Vec<Waiter> = {
            let mut waiting = self.waiting.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            self.given_up.store(true, Ordering::SeqCst);
            waiting.drain().map(|(_, waiter)| waiter).collect()
        };
        for Waiter { socket, owner, job } in held {
            let _ = self.registry.deregister(&mut SourceFd(&socket.as_raw_fd()));
            drop(socket);
            if let Err(error) = Workers::shared().submit_job(owner, job) {
                tracing::error!(%error, "a read the given-up socket poller held could not start");
            }
        }
    }

    /// Run `job` on a worker once `socket` is readable (data, end of stream, an error or a connection is waiting). The
    /// poller holds `socket` until then; the token names the watch for [`Self::forget`].
    pub(crate) fn when_readable(&self, socket: impl AsRawFd + Send + 'static, job: Job) -> std::io::Result<Token> {
        self.when_readable_for(0, socket, job)
    }

    /// [`Self::when_readable`] with the job run within `owner`'s share of the workers.
    pub(crate) fn when_readable_for(&self, owner: usize, socket: impl AsRawFd + Send + 'static, job: Job) -> std::io::Result<Token> {
        let token = Token(self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        let fd = socket.as_raw_fd();
        let mut waiting = self.waiting.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.given_up.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("the socket poller crashed too often and was given up on"));
        }
        waiting.insert(token, Waiter { socket: Box::new(socket), owner, job });
        if let Err(error) = self.registry.register(&mut SourceFd(&fd), token, Interest::READABLE) {
            let refused = waiting.remove(&token);
            drop(waiting);
            drop(refused);
            return Err(error);
        }
        Ok(token)
    }

    /// Drop the watch `token` names and the socket it holds, so a closed listener stops at once; its job is handed back
    /// for the caller to run now.
    pub(crate) fn forget(&self, token: Token) -> Option<Job> {
        let waiter = self.waiting.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&token);
        waiter.map(|Waiter { socket, job, .. }| {
            let _ = self.registry.deregister(&mut SourceFd(&socket.as_raw_fd()));
            job
        })
    }

    fn poll_once(&self, poll: &mut Poll, events: &mut Events) -> std::io::Result<()> {
        let polled = poll.poll(events, None);
        #[cfg(test)]
        if polled.is_ok() && self.fail_polls.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)).is_ok() {
            return Err(std::io::Error::other("an injected poll failure"));
        }
        polled
    }

    fn run(&self, poll: &mut Poll, events: &mut Events) -> Exit {
        loop {
            if let Err(error) = self.poll_once(poll, events) {
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Exit::Failed(format!("the socket poller's poll failed: {error}"));
            }
            for event in events.iter() {
                let waiter = self.waiting.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&event.token());
                let Some(Waiter { socket, owner, job }) = waiter else { continue };
                let _ = self.registry.deregister(&mut SourceFd(&socket.as_raw_fd()));
                drop(socket);
                if let Err(error) = Workers::shared().submit_job(owner, job) {
                    tracing::error!(%error, "a readable socket's read could not start");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::workers::job;
    use super::*;
    use std::io::Write;
    use std::net::TcpStream;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    fn pair() -> (TcpStream, TcpStream) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        (client, server)
    }

    struct ReentersOnDrop(Arc<NetPoll>, mpsc::Sender<()>);

    impl Drop for ReentersOnDrop {
        fn drop(&mut self) {
            let _ = self.0.forget(Token(0));
            let _ = self.1.send(());
        }
    }

    struct NoSocket;

    impl AsRawFd for NoSocket {
        fn as_raw_fd(&self) -> std::os::fd::RawFd {
            -1
        }
    }

    #[test]
    fn a_job_removed_on_a_failed_register_is_dropped_outside_the_lock() {
        let poll = NetPoll::start("net-poll-test-refused".to_string()).expect("a poller");
        let (dropped_tx, dropped) = mpsc::channel();
        let (answered_tx, answered) = mpsc::channel();
        let held = ReentersOnDrop(Arc::clone(&poll), dropped_tx.clone());
        let asking = Arc::clone(&poll);
        std::thread::spawn(move || {
            let refused = asking.when_readable(NoSocket, job(move || drop(held))).is_err();
            let _ = answered_tx.send(refused);
        });
        assert_eq!(answered.recv_timeout(Duration::from_secs(5)), Ok(true), "the register is refused and returns");
        assert_eq!(dropped.try_recv(), Ok(()), "the unrun job was dropped, re-entering the poller");

        let (_client, server) = pair();
        let held = ReentersOnDrop(Arc::clone(&poll), dropped_tx);
        let token = poll.when_readable(server, job(move || drop(held))).expect("control: a socket registers");
        assert!(dropped.try_recv().is_err(), "control: an accepted job is held");
        drop(poll.forget(token));
        assert_eq!(dropped.try_recv(), Ok(()));
    }

    #[test]
    fn a_read_waits_for_data_and_then_runs() {
        let poll = NetPoll::shared().expect("a poller");
        let (mut client, server) = pair();
        let (tx, rx) = mpsc::channel();
        poll.when_readable(server.try_clone().unwrap(), job(move || tx.send(()).unwrap())).unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(150)).is_err(), "nothing was sent: the read waits");
        client.write_all(b"x").unwrap();
        rx.recv_timeout(Duration::from_secs(5)).expect("readable: the read runs");
    }

    #[test]
    fn data_already_waiting_runs_the_read_at_once() {
        let poll = NetPoll::shared().expect("a poller");
        let (mut client, server) = pair();
        client.write_all(b"x").unwrap();
        std::thread::sleep(Duration::from_millis(20));
        let (tx, rx) = mpsc::channel();
        poll.when_readable(server.try_clone().unwrap(), job(move || tx.send(()).unwrap())).unwrap();
        rx.recv_timeout(Duration::from_secs(5)).expect("the waiting byte makes it readable");
    }

    #[test]
    fn edge_the_peer_closing_makes_the_socket_readable() {
        let poll = NetPoll::shared().expect("a poller");
        let (client, server) = pair();
        let (tx, rx) = mpsc::channel();
        poll.when_readable(server.try_clone().unwrap(), job(move || tx.send(()).unwrap())).unwrap();
        drop(client);
        rx.recv_timeout(Duration::from_secs(5)).expect("end of stream is readable");
    }

    #[test]
    fn a_failed_poll_restarts_the_poller_and_a_socket_registered_afterwards_still_reads() {
        let name = "net-poll-test-restart";
        let poll = NetPoll::start(name.to_string()).expect("a poller");
        let (tx, rx) = mpsc::channel();
        let (mut before_client, before_server) = pair();
        let before = tx.clone();
        poll.when_readable(before_server, job(move || before.send("before").unwrap())).unwrap();
        before_client.write_all(b"x").unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok("before"));
        assert_eq!(supervise::thread_named(name).map(|t| t.restarts), Some(0), "control: a poll that succeeds is no crash");

        poll.fail_polls.store(1, Ordering::SeqCst);
        let (mut lost_client, lost_server) = pair();
        let lost = tx.clone();
        poll.when_readable(lost_server, job(move || lost.send("lost").unwrap())).unwrap();
        lost_client.write_all(b"x").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while supervise::thread_named(name).map(|t| t.restarts) != Some(1) {
            assert!(Instant::now() < deadline, "the failed poll was not restarted: {:?}", supervise::thread_named(name));
            std::thread::sleep(Duration::from_millis(5));
        }

        let (mut after_client, after_server) = pair();
        poll.when_readable(after_server, job(move || tx.send("after").unwrap())).unwrap();
        after_client.write_all(b"x").unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok("after"), "the restarted poller still serves new sockets");
        let row = supervise::thread_named(name).expect("still running");
        assert!(!row.given_up && row.last_crash.as_deref().is_some_and(|c| c.contains("an injected poll failure")), "{row:?}");
    }

    #[test]
    fn a_poller_given_up_on_runs_the_reads_it_held_on_workers() {
        let name = "net-poll-test-give-up";
        let poll = NetPoll::start(name.to_string()).expect("a poller");
        poll.fail_polls.store(supervise::MAX_RESTARTS + 1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        let mut clients = Vec::new();
        for n in 0..=supervise::MAX_RESTARTS {
            let (mut client, server) = pair();
            let held = tx.clone();
            poll.when_readable(server, job(move || held.send(n).unwrap())).unwrap();
            client.write_all(b"x").unwrap();
            clients.push(client);
            let deadline = Instant::now() + Duration::from_secs(5);
            while !supervise::thread_named(name).is_some_and(|t| t.restarts > n as u64 || t.given_up) {
                assert!(Instant::now() < deadline, "the injected failure {n} was not seen: {:?}", supervise::thread_named(name));
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let mut ran: Vec<usize> = (0..=supervise::MAX_RESTARTS).map(|_| rx.recv_timeout(Duration::from_secs(5)).expect("a read the poller held never ran")).collect();
        ran.sort_unstable();
        assert_eq!(ran, (0..=supervise::MAX_RESTARTS).collect::<Vec<_>>());
        let (_client, server) = pair();
        assert!(poll.when_readable(server, job(|| {})).is_err(), "a read was accepted by a given-up poller");
    }
}
