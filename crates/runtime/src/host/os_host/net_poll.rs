//! The host's one socket poller (unix): a keyed read on a socket waits here for the socket to be readable, holding no
//! thread, and only then runs on a worker ([`super::workers::Workers`]), so an idle connection costs no thread.

use super::supervise::{self, Exit, Supervised};
use super::workers::Workers;
use mio::unix::SourceFd;
use mio::{Events, Interest, Poll, Registry, Token};
use std::collections::HashMap;
use std::net::TcpStream;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

type Job = Box<dyn FnOnce() + Send + 'static>;

struct Waiter {
    socket: TcpStream,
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
        std::thread::Builder::new()
            .name(name.clone())
            .spawn(move || {
                if supervise::supervise(&name, || running.run(&mut poll, &mut events)) == Supervised::GaveUp {
                    running.given_up.store(true, Ordering::SeqCst);
                }
            })
            .ok()?;
        Some(shared)
    }

    /// Run `job` on a worker once `socket` is readable (data, end of stream or an error is waiting).
    pub(crate) fn when_readable(&self, socket: TcpStream, job: Job) -> std::io::Result<()> {
        if self.given_up.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("the socket poller crashed too often and was given up on"));
        }
        let token = Token(self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        let fd = socket.as_raw_fd();
        let mut waiting = self.waiting.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        waiting.insert(token, Waiter { socket, job });
        if let Err(error) = self.registry.register(&mut SourceFd(&fd), token, Interest::READABLE) {
            waiting.remove(&token);
            return Err(error);
        }
        Ok(())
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
                let Some(Waiter { socket, job }) = waiter else { continue };
                let _ = self.registry.deregister(&mut SourceFd(&socket.as_raw_fd()));
                drop(socket);
                if let Err(error) = Workers::shared().submit(job) {
                    tracing::error!(%error, "a readable socket's read could not start");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    fn pair() -> (TcpStream, TcpStream) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        (client, server)
    }

    #[test]
    fn a_read_waits_for_data_and_then_runs() {
        let poll = NetPoll::shared().expect("a poller");
        let (mut client, server) = pair();
        let (tx, rx) = mpsc::channel();
        poll.when_readable(server.try_clone().unwrap(), Box::new(move || tx.send(()).unwrap())).unwrap();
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
        poll.when_readable(server.try_clone().unwrap(), Box::new(move || tx.send(()).unwrap())).unwrap();
        rx.recv_timeout(Duration::from_secs(5)).expect("the waiting byte makes it readable");
    }

    #[test]
    fn edge_the_peer_closing_makes_the_socket_readable() {
        let poll = NetPoll::shared().expect("a poller");
        let (client, server) = pair();
        let (tx, rx) = mpsc::channel();
        poll.when_readable(server.try_clone().unwrap(), Box::new(move || tx.send(()).unwrap())).unwrap();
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
        poll.when_readable(before_server, Box::new(move || before.send("before").unwrap())).unwrap();
        before_client.write_all(b"x").unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok("before"));
        assert_eq!(supervise::thread_named(name).map(|t| t.restarts), Some(0), "control: a poll that succeeds is no crash");

        poll.fail_polls.store(1, Ordering::SeqCst);
        let (mut lost_client, lost_server) = pair();
        let lost = tx.clone();
        poll.when_readable(lost_server, Box::new(move || lost.send("lost").unwrap())).unwrap();
        lost_client.write_all(b"x").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while supervise::thread_named(name).map(|t| t.restarts) != Some(1) {
            assert!(Instant::now() < deadline, "the failed poll was not restarted: {:?}", supervise::thread_named(name));
            std::thread::sleep(Duration::from_millis(5));
        }

        let (mut after_client, after_server) = pair();
        poll.when_readable(after_server, Box::new(move || tx.send("after").unwrap())).unwrap();
        after_client.write_all(b"x").unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok("after"), "the restarted poller still serves new sockets");
        let row = supervise::thread_named(name).expect("still running");
        assert!(!row.given_up && row.last_crash.as_deref().is_some_and(|c| c.contains("an injected poll failure")), "{row:?}");
    }
}
