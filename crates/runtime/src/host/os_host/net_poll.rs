//! The host's one socket poller (unix): a keyed read on a socket waits here for the socket to be readable, holding no
//! thread, and only then runs on a worker ([`super::workers::Workers`]), so an idle connection costs no thread.

use super::workers::Workers;
use mio::unix::SourceFd;
use mio::{Events, Interest, Poll, Registry, Token};
use std::collections::HashMap;
use std::net::TcpStream;
use std::os::fd::AsRawFd;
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
}

impl NetPoll {
    /// The process's poller, or `None` when the system refused one (each read then runs on a worker at once).
    pub(crate) fn shared() -> Option<&'static Arc<NetPoll>> {
        static SHARED: OnceLock<Option<Arc<NetPoll>>> = OnceLock::new();
        SHARED
            .get_or_init(|| {
                let poll = Poll::new().map_err(|error| tracing::error!(%error, "no socket poller; reads take a worker each")).ok()?;
                let registry = poll.registry().try_clone().ok()?;
                let shared = Arc::new(NetPoll { registry, waiting: Mutex::new(HashMap::new()), next: std::sync::atomic::AtomicUsize::new(1) });
                let running = Arc::clone(&shared);
                std::thread::Builder::new().name("net-poll".to_string()).spawn(move || running.run(poll)).ok()?;
                Some(shared)
            })
            .as_ref()
    }

    /// Run `job` on a worker once `socket` is readable (data, end of stream or an error is waiting).
    pub(crate) fn when_readable(&self, socket: TcpStream, job: Job) -> std::io::Result<()> {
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

    fn run(self: Arc<Self>, mut poll: Poll) {
        let mut events = Events::with_capacity(256);
        loop {
            if let Err(error) = poll.poll(&mut events, None) {
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                tracing::error!(%error, "the socket poller stopped");
                return;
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
    use std::time::Duration;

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
}
