//! Cancellable ureq socket connector shared by Provider and MCP HTTPS adapters.

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::net::ipproto::TCP;
use rustix::net::sockopt::socket_error;
use rustix::net::{AddressFamily, SocketFlags, SocketType, connect, socket_with};
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use ureq::Error as UreqError;
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, Either, LazyBuffers, NextTimeout, Transport,
};

const CONNECT_CANCEL_POLL: Duration = Duration::from_millis(50);

#[derive(Default)]
struct SocketCancellationState {
    cancelled: AtomicBool,
    active_sockets: Mutex<Vec<Weak<TcpStream>>>,
}

/// Concurrent discovery exchanges share one cancellation token.
#[derive(Clone, Default)]
pub struct SocketCancellation(Arc<SocketCancellationState>);

impl SocketCancellation {
    pub fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::Release);
        let active = self
            .0
            .active_sockets
            .lock()
            .expect("socket cancellation lock poisoned");
        for socket in active.iter().filter_map(Weak::upgrade) {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::Acquire)
    }

    /// Reset a reusable owner token between dispatches.
    pub fn reset(&self) {
        self.0.cancelled.store(false, Ordering::Release);
    }

    fn register(&self, socket: &Arc<TcpStream>) {
        self.0
            .active_sockets
            .lock()
            .expect("socket cancellation lock poisoned")
            .push(Arc::downgrade(socket));
        // Close the registration race: cancellation may happen after the connect
        // loop checked its flag but before it published the active stream.
        if self.is_cancelled() {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }

    fn unregister(&self, socket: &Arc<TcpStream>) {
        let socket = Arc::downgrade(socket);
        self.0
            .active_sockets
            .lock()
            .expect("socket cancellation lock poisoned")
            .retain(|candidate| !candidate.ptr_eq(&socket));
    }
}

impl fmt::Debug for SocketCancellation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SocketCancellation")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

/// ureq connector that gives an owner token direct shutdown access to the active TCP socket.
#[derive(Clone, Debug)]
pub struct AbortableTcpConnector {
    cancellation: SocketCancellation,
    idle_timeout: Duration,
}

impl AbortableTcpConnector {
    pub fn new(cancellation: SocketCancellation, idle_timeout: Duration) -> Self {
        Self {
            cancellation,
            idle_timeout,
        }
    }
}

impl<In: Transport> Connector<In> for AbortableTcpConnector {
    type Out = Either<In, AbortableTcpTransport>;

    fn connect(
        &self,
        details: &ConnectionDetails,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, UreqError> {
        if let Some(transport) = chained {
            return Ok(Some(Either::A(transport)));
        }
        let stream = connect_tcp(details, &self.cancellation)?;
        let buffers = LazyBuffers::new(
            details.config.input_buffer_size(),
            details.config.output_buffer_size(),
        );
        Ok(Some(Either::B(AbortableTcpTransport::new(
            stream,
            buffers,
            self.cancellation.clone(),
            self.idle_timeout,
        ))))
    }
}

fn connect_tcp(
    details: &ConnectionDetails<'_>,
    cancellation: &SocketCancellation,
) -> Result<TcpStream, UreqError> {
    let deadline = details
        .timeout
        .not_zero()
        .map(|timeout| Instant::now() + *timeout);
    let mut last_error = None;
    for address in &details.addrs {
        if cancellation.is_cancelled() {
            return Err(cancelled_io_error());
        }
        let timeout = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
        if timeout.is_some_and(|timeout| timeout.is_zero()) {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "HTTP connect timed out").into());
        }
        match connect_address(*address, timeout, details.config.no_delay(), cancellation) {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| {
        io::Error::new(
            io::ErrorKind::ConnectionRefused,
            "HTTP endpoint has no address",
        )
        .into()
    }))
}

fn connect_address(
    address: SocketAddr,
    timeout: Option<Duration>,
    no_delay: bool,
    cancellation: &SocketCancellation,
) -> Result<TcpStream, UreqError> {
    let family = match address {
        SocketAddr::V4(_) => AddressFamily::INET,
        SocketAddr::V6(_) => AddressFamily::INET6,
    };
    let socket = socket_with(
        family,
        SocketType::STREAM,
        SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
        Some(TCP),
    )
    .map_err(errno_error)?;
    match connect(&socket, &address) {
        Ok(()) => {}
        Err(rustix::io::Errno::INPROGRESS | rustix::io::Errno::WOULDBLOCK) => {
            wait_for_connection(&socket, timeout, cancellation)?;
        }
        Err(error) => return Err(errno_error(error)),
    }
    if cancellation.is_cancelled() {
        return Err(cancelled_io_error());
    }
    let stream = TcpStream::from(socket);
    stream.set_nonblocking(false)?;
    if no_delay {
        stream.set_nodelay(true)?;
    }
    Ok(stream)
}

fn wait_for_connection(
    socket: &impl std::os::fd::AsFd,
    timeout: Option<Duration>,
    cancellation: &SocketCancellation,
) -> Result<(), UreqError> {
    let started = Instant::now();
    loop {
        if cancellation.is_cancelled() {
            return Err(cancelled_io_error());
        }
        let wait = timeout
            .map(|timeout| timeout.saturating_sub(started.elapsed()))
            .unwrap_or(CONNECT_CANCEL_POLL)
            .min(CONNECT_CANCEL_POLL);
        if wait.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "HTTP connect timed out").into());
        }
        let timeout = Timespec {
            tv_sec: wait.as_secs() as i64,
            tv_nsec: i64::from(wait.subsec_nanos()),
        };
        let mut poll_fd = [PollFd::new(socket, PollFlags::OUT)];
        match poll(&mut poll_fd, Some(&timeout)) {
            Ok(0) => continue,
            Ok(_) => match socket_error(socket).map_err(errno_error)? {
                Ok(()) => return Ok(()),
                Err(error) => return Err(errno_error(error)),
            },
            Err(rustix::io::Errno::INTR) => continue,
            Err(error) => return Err(errno_error(error)),
        }
    }
}

fn errno_error(error: rustix::io::Errno) -> UreqError {
    io::Error::from_raw_os_error(error.raw_os_error()).into()
}

fn cancelled_io_error() -> UreqError {
    io::Error::new(io::ErrorKind::ConnectionAborted, "HTTP transport cancelled").into()
}

fn normalize_socket_timeout_error(error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::WouldBlock {
        // On Unix, an SO_RCVTIMEO/SO_SNDTIMEO expiry may surface as EAGAIN.
        // These calls use blocking sockets with a timeout configured immediately
        // before I/O, so WouldBlock here represents the same timeout as TimedOut.
        io::Error::new(io::ErrorKind::TimedOut, error)
    } else {
        error
    }
}

#[doc(hidden)]
pub struct AbortableTcpTransport {
    stream: Arc<TcpStream>,
    buffers: LazyBuffers,
    cancellation: SocketCancellation,
    idle_timeout: Duration,
    read_timeout: Option<Duration>,
    write_timeout: Option<Duration>,
}

impl AbortableTcpTransport {
    fn new(
        stream: TcpStream,
        buffers: LazyBuffers,
        cancellation: SocketCancellation,
        idle_timeout: Duration,
    ) -> Self {
        let stream = Arc::new(stream);
        cancellation.register(&stream);
        Self {
            stream,
            buffers,
            cancellation,
            idle_timeout,
            read_timeout: None,
            write_timeout: None,
        }
    }

    fn update_timeout(
        next: NextTimeout,
        idle_timeout: Duration,
        previous: &mut Option<Duration>,
        stream: &TcpStream,
        set: impl Fn(&TcpStream, Option<Duration>) -> io::Result<()>,
    ) -> Result<(), UreqError> {
        let timeout = Some(
            next.not_zero()
                .map(|duration| (*duration).min(idle_timeout))
                .unwrap_or(idle_timeout),
        );
        if timeout != *previous {
            set(stream, timeout)?;
            *previous = timeout;
        }
        Ok(())
    }
}

impl Transport for AbortableTcpTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), UreqError> {
        Self::update_timeout(
            timeout,
            self.idle_timeout,
            &mut self.write_timeout,
            &self.stream,
            TcpStream::set_write_timeout,
        )?;
        (&*self.stream)
            .write_all(&self.buffers.output()[..amount])
            .map_err(|error| UreqError::from(normalize_socket_timeout_error(error)))
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, UreqError> {
        Self::update_timeout(
            timeout,
            self.idle_timeout,
            &mut self.read_timeout,
            &self.stream,
            TcpStream::set_read_timeout,
        )?;
        let amount = (&*self.stream)
            .read(self.buffers.input_append_buf())
            .map_err(|error| UreqError::from(normalize_socket_timeout_error(error)))?;
        if amount == 0 && self.cancellation.is_cancelled() {
            return Err(cancelled_io_error());
        }
        self.buffers.input_appended(amount);
        Ok(amount > 0)
    }

    fn is_open(&mut self) -> bool {
        if self.cancellation.is_cancelled() || self.stream.set_nonblocking(true).is_err() {
            return false;
        }
        let mut stream = &*self.stream;
        let mut byte = [0_u8; 1];
        let open = matches!(stream.read(&mut byte), Err(error) if error.kind() == io::ErrorKind::WouldBlock);
        let _ = self.stream.set_nonblocking(false);
        open
    }
}

impl Drop for AbortableTcpTransport {
    fn drop(&mut self) {
        self.cancellation.unregister(&self.stream);
    }
}

impl fmt::Debug for AbortableTcpTransport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AbortableTcpTransport")
            .field("address", &self.stream.peer_addr().ok())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;
    use std::thread;
    use ureq::Timeout;
    use ureq::unversioned::transport::{LazyBuffers, NextTimeout, Transport};

    #[test]
    fn cancellation_before_socket_registration_shuts_down_the_new_socket() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let peer = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut byte = [0_u8; 1];
            stream.read(&mut byte).unwrap()
        });
        let stream = Arc::new(TcpStream::connect(address).unwrap());
        let cancellation = SocketCancellation::default();
        cancellation.cancel();
        cancellation.register(&stream);
        assert_eq!(peer.join().unwrap(), 0);
        cancellation.unregister(&stream);
    }

    #[test]
    fn cancelling_parallel_discovery_closes_every_registered_socket() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let cancellation = SocketCancellation::default();
        let connect = || {
            let stream = Arc::new(TcpStream::connect(listener.local_addr().unwrap()).unwrap());
            let (peer, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            cancellation.register(&stream);
            (stream, peer)
        };
        let (first, _first_peer) = connect();
        let (finished, mut finished_peer) = connect();
        let (last, _last_peer) = connect();
        cancellation.unregister(&finished);
        cancellation.cancel();

        for mut socket in [first.as_ref(), last.as_ref()] {
            assert_eq!(socket.read(&mut [0]).unwrap(), 0);
        }
        finished_peer.write_all(b"x").unwrap();
        assert_eq!((&*finished).read(&mut [0]).unwrap(), 1);
    }

    #[test]
    fn cancellation_shuts_down_an_active_blocking_read() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
        let peer = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            accepted_tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(100));
            drop(stream);
        });
        let stream = Arc::new(TcpStream::connect(address).unwrap());
        let cancellation = SocketCancellation::default();
        cancellation.register(&stream);
        accepted_rx.recv().unwrap();
        let read_stream = Arc::clone(&stream);
        let reader = std::thread::spawn(move || {
            let mut byte = [0_u8; 1];
            (&*read_stream).read(&mut byte)
        });
        cancellation.cancel();
        assert!(reader.join().unwrap().is_ok());
        cancellation.unregister(&stream);
        peer.join().unwrap();
    }
    fn socket_timeout(after: Duration) -> NextTimeout {
        NextTimeout {
            after: after.into(),
            reason: Timeout::RecvBody,
        }
    }

    fn test_transport(stream: TcpStream, idle_timeout: Duration) -> AbortableTcpTransport {
        AbortableTcpTransport::new(
            stream,
            LazyBuffers::new(1024, 1024),
            SocketCancellation::default(),
            idle_timeout,
        )
    }

    #[test]
    fn idle_timeout_is_reset_by_progressing_socket_reads() {
        let idle_timeout = Duration::from_millis(100);
        let fragment_delay = Duration::from_millis(35);
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let (accepted_tx, accepted_rx) = mpsc::sync_channel(0);
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            accepted_tx.send(()).unwrap();
            for byte in b"abcde" {
                socket.write_all(&[*byte]).unwrap();
                thread::sleep(fragment_delay);
            }
        });

        let stream = TcpStream::connect(address).unwrap();
        accepted_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let mut transport = test_transport(stream, idle_timeout);
        let started = Instant::now();
        let mut received = 0;
        while received < 5 {
            assert!(
                transport
                    .await_input(socket_timeout(Duration::from_secs(1)))
                    .unwrap()
            );
            let amount = transport.buffers().input().len();
            assert!(amount > 0);
            received += amount;
            transport.buffers().input_consume(amount);
        }
        assert!(started.elapsed() >= idle_timeout);
        server.join().unwrap();
    }

    #[test]
    fn idle_timeout_ends_a_stalled_socket_read() {
        let idle_timeout = Duration::from_millis(100);
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let (accepted_tx, accepted_rx) = mpsc::sync_channel(0);
        let (release_tx, release_rx) = mpsc::sync_channel(0);
        let server = thread::spawn(move || {
            let (_socket, _) = listener.accept().unwrap();
            accepted_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(1));
        });

        let stream = TcpStream::connect(address).unwrap();
        accepted_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let mut transport = test_transport(stream, idle_timeout);
        let started = Instant::now();
        let error = transport
            .await_input(socket_timeout(Duration::from_secs(1)))
            .unwrap_err();
        assert!(started.elapsed() >= idle_timeout.saturating_sub(Duration::from_millis(20)));
        assert!(matches!(
            error,
            UreqError::Io(error) if error.kind() == io::ErrorKind::TimedOut
        ));
        release_tx.send(()).unwrap();
        server.join().unwrap();
    }
}
