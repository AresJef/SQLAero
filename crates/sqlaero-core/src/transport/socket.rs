//! Mio-backed socket readiness, with platform handling confined to this module.

use super::deadline::{Direction, IoBudget, TimeoutKind};
use mio::event::Source;
use mio::{Events, Interest, Poll, Registry, Token};
use socket2::{SockRef, TcpKeepalive};
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr};
#[cfg(unix)]
use std::path::Path;
use std::time::Duration;

/// Default TCP idle time before sending the first keepalive probe.
pub const DEFAULT_TCP_KEEPALIVE_SECS: u16 = 60;

/// Native socket or timeout failure, without a Python exception dependency.
#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    /// A real socket, registration or polling failure.
    #[error("socket I/O failed: {0}")]
    Io(#[from] io::Error),
    /// One applicable monotonic budget expired.
    #[error(transparent)]
    Timeout(#[from] TimeoutKind),
}

/// A readiness return is either usable input/output or a control-check boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitStatus {
    /// Retry the nonblocking socket operation; readiness may be spurious.
    Ready,
    /// Recheck host interruption before continuing with the same native state.
    Control,
}

#[derive(Debug)]
enum Socket {
    Tcp(mio::net::TcpStream, Option<u16>),
    #[cfg(unix)]
    Unix(mio::net::UnixStream),
}

impl Source for Socket {
    fn register(
        &mut self,
        registry: &Registry,
        token: Token,
        interests: Interest,
    ) -> io::Result<()> {
        match self {
            Self::Tcp(stream, _) => stream.register(registry, token, interests),
            #[cfg(unix)]
            Self::Unix(stream) => stream.register(registry, token, interests),
        }
    }
    fn reregister(
        &mut self,
        registry: &Registry,
        token: Token,
        interests: Interest,
    ) -> io::Result<()> {
        match self {
            Self::Tcp(stream, _) => stream.reregister(registry, token, interests),
            #[cfg(unix)]
            Self::Unix(stream) => stream.reregister(registry, token, interests),
        }
    }
    fn deregister(&mut self, registry: &Registry) -> io::Result<()> {
        match self {
            Self::Tcp(stream, _) => stream.deregister(registry),
            #[cfg(unix)]
            Self::Unix(stream) => stream.deregister(registry),
        }
    }
}

/// One owned nonblocking socket and its local readiness poller. No background
/// worker, global dispatcher or platform-specific SQL path is introduced.
#[derive(Debug)]
pub struct Transport {
    socket: Socket,
    poll: Poll,
    events: Events,
    interest: Interest,
    connected: bool,
}

impl Transport {
    /// Start a TCP connection. Completion must be confirmed with connected().
    ///
    /// # Errors
    /// Returns actual socket-option, connection-start or registration failures.
    pub fn tcp(address: SocketAddr) -> Result<Self, TransportError> {
        Self::tcp_with_keepalive(address, Some(DEFAULT_TCP_KEEPALIVE_SECS))
    }

    pub(crate) fn tcp_with_keepalive(
        address: SocketAddr,
        keepalive: Option<u16>,
    ) -> Result<Self, TransportError> {
        let socket = mio::net::TcpStream::connect(address)?;
        Self::new(Socket::Tcp(socket, keepalive))
    }

    /// Start a Unix-domain connection using a normalized native path.
    ///
    /// # Errors
    /// Returns actual connection-start or registration failures.
    #[cfg(unix)]
    pub fn unix(path: &Path) -> Result<Self, TransportError> {
        Self::new(Socket::Unix(mio::net::UnixStream::connect(path)?))
    }

    fn new(mut socket: Socket) -> Result<Self, TransportError> {
        let poll = Poll::new()?;
        let interest = Interest::READABLE.add(Interest::WRITABLE);
        poll.registry().register(&mut socket, Token(0), interest)?;
        Ok(Self {
            socket,
            poll,
            events: Events::with_capacity(4),
            interest,
            connected: false,
        })
    }

    /// Confirm completion using SO_ERROR and the actual connected peer.
    ///
    /// # Errors
    /// Returns the real connection failure; a readiness event alone is not success.
    pub fn connected(&mut self) -> Result<bool, TransportError> {
        if self.connected {
            return Ok(true);
        }
        let (failure, peer) = match &self.socket {
            Socket::Tcp(socket, _) => (socket.take_error()?, socket.peer_addr().map(|_| ())),
            #[cfg(unix)]
            Socket::Unix(socket) => (socket.take_error()?, socket.peer_addr().map(|_| ())),
        };
        if let Some(error) = failure {
            return Err(error.into());
        }
        match peer {
            Ok(()) => {
                match &self.socket {
                    Socket::Tcp(socket, keepalive) => {
                        socket.set_nodelay(true)?;
                        let sock = SockRef::from(socket);
                        match keepalive {
                            Some(seconds) => sock.set_tcp_keepalive(
                                &TcpKeepalive::new()
                                    .with_time(Duration::from_secs(u64::from(*seconds)))
                                    .with_interval(Duration::from_secs(10)),
                            )?,
                            None => sock.set_keepalive(false)?,
                        }
                    }
                    #[cfg(unix)]
                    Socket::Unix(_) => {}
                }
                self.connected = true;
                Ok(true)
            }
            Err(error) if connection_pending(&error) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// Borrow raw network I/O while accounting only actual positive transfers.
    pub fn io<'a>(&'a mut self, budget: &'a mut IoBudget) -> SocketIo<'a> {
        SocketIo {
            socket: &mut self.socket,
            budget,
        }
    }

    /// Wait for the needed direction within the existing budget. Timeout and
    /// OS interruption return control; neither restarts a deadline or interval.
    ///
    /// # Errors
    /// Returns a real poll/registration failure or the applicable timeout.
    pub fn wait(
        &mut self,
        direction: Direction,
        budget: &mut IoBudget,
    ) -> Result<WaitStatus, TransportError> {
        let interest = match direction {
            Direction::Read => Interest::READABLE,
            Direction::Write => Interest::WRITABLE,
        };
        if self.interest != interest {
            self.poll
                .registry()
                .reregister(&mut self.socket, Token(0), interest)?;
            self.interest = interest;
        }
        let duration = budget.wait_duration(direction)?;
        match self.poll.poll(&mut self.events, Some(duration)) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                return Ok(WaitStatus::Control);
            }
            Err(error) => return Err(error.into()),
        }
        budget.check_io(direction)?;
        for event in self.events.iter() {
            let ready = match direction {
                Direction::Read => event.is_readable() || event.is_read_closed(),
                Direction::Write => event.is_writable() || event.is_write_closed(),
            };
            if ready || event.is_error() {
                return Ok(WaitStatus::Ready);
            }
        }
        budget.check()?;
        Ok(WaitStatus::Control)
    }

    /// Disable both directions locally. This does not prove the server canceled
    /// an in-flight statement or rolled back a transaction.
    ///
    /// # Errors
    /// Returns the actual local shutdown error.
    pub fn shutdown(&self) -> Result<(), TransportError> {
        match &self.socket {
            Socket::Tcp(socket, _) => socket.shutdown(Shutdown::Both)?,
            #[cfg(unix)]
            Socket::Unix(socket) => socket.shutdown(Shutdown::Both)?,
        }
        Ok(())
    }
}

fn connection_pending(error: &io::Error) -> bool {
    if matches!(
        error.kind(),
        io::ErrorKind::NotConnected | io::ErrorKind::WouldBlock
    ) {
        return true;
    }
    // The standard InProgress variant is still unstable. Use the mature
    // platform constant at this socket boundary, never a copied numeric errno.
    #[cfg(unix)]
    if error.raw_os_error() == Some(libc::EINPROGRESS) {
        return true;
    }
    false
}

/// A short-lived raw-socket borrow used by framing or TLS record processing.
pub struct SocketIo<'a> {
    socket: &'a mut Socket,
    budget: &'a mut IoBudget,
}

impl Read for SocketIo<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.budget
            .check_io(Direction::Read)
            .map_err(|error| io::Error::new(io::ErrorKind::TimedOut, error))?;
        let length = match self.socket {
            Socket::Tcp(socket, _) => socket.read(bytes),
            #[cfg(unix)]
            Socket::Unix(socket) => socket.read(bytes),
        }?;
        if length > 0 {
            self.budget.progress(Direction::Read);
        }
        Ok(length)
    }
}

impl Socket {
    fn write_parts(&mut self, first: &[u8], second: &[u8]) -> io::Result<usize> {
        // Unknown targets retain the scalar writer's signal policy. Framing
        // advances by the returned count and retries the remaining payload.
        let scalar = |socket: &mut Self| match socket {
            Self::Tcp(stream, _) => stream.write(first),
            #[cfg(unix)]
            Self::Unix(stream) => stream.write(first),
        };
        if second.is_empty() {
            return scalar(self);
        }

        std::cfg_select! {
            any(target_vendor = "apple", windows) => {
                // Mio sets SO_NOSIGPIPE on Apple. Windows uses WSASend.
                let slices = [io::IoSlice::new(first), io::IoSlice::new(second)];
                match self {
                    Self::Tcp(stream, _) => stream.write_vectored(&slices),
                    #[cfg(unix)]
                    Self::Unix(stream) => stream.write_vectored(&slices),
                }
            }
            any(
                target_os = "linux", target_os = "android", target_os = "hurd",
                target_os = "dragonfly", target_os = "freebsd", target_os = "openbsd",
                target_os = "netbsd", target_os = "solaris", target_os = "illumos",
                target_os = "haiku", target_os = "nto", target_os = "qnx", target_os = "cygwin",
            ) => {
                // Match std's scalar MSG_NOSIGNAL policy. Unlike writev, sendmsg
                // accepts flags. Keep mio's WouldBlock handling via try_io.
                let slices = [io::IoSlice::new(first), io::IoSlice::new(second)];
                let send = |socket: SockRef<'_>| {
                    socket.send_vectored_with_flags(&slices, libc::MSG_NOSIGNAL)
                };
                match self {
                    Self::Tcp(stream, _) => stream.try_io(|| send(SockRef::from(&*stream))),
                    Self::Unix(stream) => stream.try_io(|| send(SockRef::from(&*stream))),
                }
            }
            _ => { scalar(self) }
        }
    }
}

impl SocketIo<'_> {
    pub(super) fn write_parts(&mut self, first: &[u8], second: &[u8]) -> io::Result<usize> {
        self.budget
            .check_io(Direction::Write)
            .map_err(|error| io::Error::new(io::ErrorKind::TimedOut, error))?;
        let length = self.socket.write_parts(first, second)?;
        if length > 0 {
            self.budget.progress(Direction::Write);
        }
        Ok(length)
    }
}

impl Write for SocketIo<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.write_parts(bytes, &[])
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn connected_applies_tcp_keepalive_to_the_socket() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    for seconds in [Some(120), None] {
        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let _peer = listener.accept().unwrap();
        client.set_nonblocking(true).unwrap();
        let probe = SockRef::from(&client);
        probe.set_keepalive(seconds.is_none()).unwrap();
        let stream = mio::net::TcpStream::from_std(client.try_clone().unwrap());
        let mut transport = Transport::new(Socket::Tcp(stream, seconds)).unwrap();
        assert!(transport.connected().unwrap());
        assert!(client.nodelay().unwrap());
        assert_eq!(probe.keepalive().unwrap(), seconds.is_some());
    }
}

#[cfg(test)]
fn check_plain_writes(mut socket: Socket, mut peer: impl Read) {
    let timeout = Duration::from_secs(3);
    let mut budget = IoBudget::new(TimeoutKind::Operation, Some(timeout), None, None);
    let mut writer = SocketIo {
        socket: &mut socket,
        budget: &mut budget,
    };
    let first = writer.write_parts(b"head", b"body").unwrap();
    assert!(matches!(first, 4 | 8));
    if first == 4 {
        assert_eq!(writer.write_parts(b"body", &[]).unwrap(), 4);
    }
    let mut bytes = [0; 8];
    peer.read_exact(&mut bytes).unwrap();
    assert_eq!(&bytes, b"headbody");
    drop(peer);

    // A TCP FIN can allow one more local send before the reset arrives.
    loop {
        match writer.write_parts(b"head", b"body") {
            Ok(n) => assert!(n > 0),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => {
                assert!(
                    matches!(
                        error.kind(),
                        io::ErrorKind::BrokenPipe
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::ConnectionAborted
                            | io::ErrorKind::NotConnected
                    ),
                    "{error:?}"
                );
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn plain_tcp_write_reports_peer_close() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (peer, _) = listener.accept().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    client.set_nonblocking(true).unwrap();
    check_plain_writes(
        Socket::Tcp(mio::net::TcpStream::from_std(client), None),
        peer,
    );
}

#[cfg(unix)]
#[test]
fn plain_unix_write_reports_peer_close() {
    let (client, peer) = std::os::unix::net::UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    client.set_nonblocking(true).unwrap();
    check_plain_writes(Socket::Unix(mio::net::UnixStream::from_std(client)), peer);
}
