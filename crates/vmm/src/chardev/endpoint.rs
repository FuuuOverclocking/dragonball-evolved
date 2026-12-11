//! Host character-device endpoints (`Stdio`, `Unix`, `Null`, and test pipes).
//!
//! `Stdio` never sets `O_NONBLOCK` on `STDIN_FILENO` or `STDOUT_FILENO`, avoiding mutation of the
//! parent shell's shared open file description. Input is driven by a tiny dedicated `poll` thread
//! that stops reading stdin whenever the guest is not `Running`, and output probes `POLLOUT` with
//! a zero timeout before writing, buffering overflow into a bounded ring.

use std::collections::VecDeque;
use std::io;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};

use logger::{info, info_unlimited, warn};
use rustix::event::{EventfdFlags, PollFd, PollFlags, Timespec, eventfd, poll};
use rustix::io::{read, write};
use rustix::stdio::{stdin, stdout};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;

use crate::chardev::terminal::{RawTerminalGuard, StdioClaim};
use crate::decision::spec::ConsoleEndpointSpec;

/// Capacity of the bounded output ring buffer (64 KiB) protecting `vmm-main` from slow readers.
const SERIAL_BUFFER_CAPACITY: usize = 64 * 1024;
/// Bounded RX message queue depth from the `stdin-reader` thread to `vmm-main`.
const STDIN_RX_QUEUE_CAPACITY: usize = 64;

/// Errors returned while constructing a host [`ChardevEndpoint`].
#[derive(Debug, thiserror::Error)]
pub(crate) enum ChardevError {
    #[error("stdio endpoint is already claimed by another device")]
    StdioAlreadyClaimed,
    #[error("configure host terminal raw mode: {0}")]
    Terminal(#[source] io::Error),
    #[error("create stdin reader wake eventfd: {0}")]
    EventFd(#[source] io::Error),
    #[error("spawn stdin reader thread: {0}")]
    SpawnStdinThread(#[source] io::Error),
    #[error("bind console unix socket {path}: {source}")]
    BindUnix {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// Bounded drop-oldest ring buffer for non-blocking guest serial output.
#[derive(Debug)]
struct SerialBuffer {
    bytes: VecDeque<u8>,
    capacity: usize,
}

impl SerialBuffer {
    fn new(capacity: usize) -> Self {
        Self {
            bytes: VecDeque::with_capacity(capacity.min(4096)),
            capacity,
        }
    }

    fn push_slice(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if data.len() >= self.capacity {
            self.bytes.clear();
            self.bytes.extend(&data[data.len() - self.capacity..]);
            return;
        }
        let overflow = (self.bytes.len() + data.len()).saturating_sub(self.capacity);
        if overflow > 0 {
            self.bytes.drain(..overflow);
        }
        self.bytes.extend(data);
    }

    fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

/// Dedicated host-stdin reader thread that never mutates `O_NONBLOCK` on fd 0.
struct StdinReader {
    rx_enabled: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    wake: Arc<OwnedFd>,
    rx: mpsc::Receiver<Vec<u8>>,
    done_rx: mpsc::Receiver<()>,
    handle: Option<JoinHandle<()>>,
}

impl StdinReader {
    fn spawn() -> Result<Self, ChardevError> {
        let wake_fd = eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)
            .map_err(|err| ChardevError::EventFd(io::Error::from(err)))?;
        let wake = Arc::new(wake_fd);
        let rx_enabled = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel(STDIN_RX_QUEUE_CAPACITY);
        let (done_tx, done_rx) = mpsc::channel(1);

        let thread_wake = Arc::clone(&wake);
        let thread_enabled = Arc::clone(&rx_enabled);
        let thread_stop = Arc::clone(&stop);

        let handle = thread::Builder::new()
            .name("stdin-reader".into())
            .spawn(move || {
                stdin_reader_loop(thread_wake, thread_enabled, thread_stop, tx);
                let _ = done_tx.try_send(());
            })
            .map_err(ChardevError::SpawnStdinThread)?;

        Ok(Self {
            rx_enabled,
            stop,
            wake,
            rx,
            done_rx,
            handle: Some(handle),
        })
    }

    fn set_rx_enabled(&self, enabled: bool) {
        self.rx_enabled.store(enabled, Ordering::Release);
        signal_eventfd(&self.wake);
    }

    fn request_stop(&self) {
        self.rx_enabled.store(false, Ordering::Release);
        self.stop.store(true, Ordering::Release);
        signal_eventfd(&self.wake);
    }

    fn join_if_done(&mut self) -> bool {
        if self.handle.is_none() {
            return true;
        }
        if self.done_rx.try_recv().is_ok() {
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
            return true;
        }
        false
    }

    async fn wait_done(&mut self) {
        if self.handle.is_none() {
            return;
        }
        let _ = self.done_rx.recv().await;
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for StdinReader {
    fn drop(&mut self) {
        // Non-blocking shutdown notification only; never block in `Drop`.
        self.request_stop();
    }
}

fn signal_eventfd(fd: &OwnedFd) {
    let _ = write(fd, &1u64.to_ne_bytes());
}

fn drain_eventfd(fd: &OwnedFd) {
    let mut buf = [0u8; 8];
    let _ = read(fd, &mut buf);
}

fn stdin_reader_loop(
    wake: Arc<OwnedFd>,
    rx_enabled: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    tx: mpsc::Sender<Vec<u8>>,
) {
    let mut eof = false;
    let mut buf = [0u8; 64];
    let stdin_fd = stdin();

    while !stop.load(Ordering::Acquire) {
        let poll_stdin = !eof && rx_enabled.load(Ordering::Acquire);
        if poll_stdin {
            let mut fds = [
                PollFd::new(&wake, PollFlags::IN),
                PollFd::new(&stdin_fd, PollFlags::IN),
            ];
            match poll(&mut fds, None) {
                Ok(_) => {}
                Err(rustix::io::Errno::INTR) => continue,
                Err(_) => break,
            }
            if fds[0].revents().contains(PollFlags::IN) {
                drain_eventfd(&wake);
            }
            if stop.load(Ordering::Acquire) {
                break;
            }
            if !rx_enabled.load(Ordering::Acquire) {
                continue;
            }
            let stdin_revents = fds[1].revents();
            if stdin_revents.contains(PollFlags::IN) {
                match read(stdin_fd, &mut buf) {
                    Ok(0) => {
                        eof = true;
                    }
                    Ok(n) => {
                        if tx.blocking_send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(rustix::io::Errno::INTR | rustix::io::Errno::AGAIN) => {}
                    Err(_) => {
                        eof = true;
                    }
                }
            } else if stdin_revents.intersects(PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL) {
                eof = true;
            }
        } else {
            let mut fds = [PollFd::new(&wake, PollFlags::IN)];
            match poll(&mut fds, None) {
                Ok(_) => {
                    if fds[0].revents().contains(PollFlags::IN) {
                        drain_eventfd(&wake);
                    }
                }
                Err(rustix::io::Errno::INTR) => continue,
                Err(_) => break,
            }
        }
    }
}

/// Owned Unix domain socket console endpoint serving one client at a time.
struct UnixEndpoint {
    path: PathBuf,
    listener: UnixListener,
    stream: Option<UnixStream>,
    tx_buffer: SerialBuffer,
}

impl UnixEndpoint {
    fn bind(path: PathBuf) -> Result<Self, ChardevError> {
        let listener = UnixListener::bind(&path).map_err(|source| ChardevError::BindUnix {
            path: path.clone(),
            source,
        })?;
        info_unlimited!("Console Unix socket listening on {}", path.display());
        Ok(Self {
            path,
            listener,
            stream: None,
            tx_buffer: SerialBuffer::new(SERIAL_BUFFER_CAPACITY),
        })
    }

    fn write_bytes(&mut self, data: &[u8]) {
        self.tx_buffer.push_slice(data);
        self.try_flush_nonblocking();
    }

    fn try_flush_nonblocking(&mut self) {
        let Some(stream) = self.stream.as_mut() else {
            return;
        };
        while !self.tx_buffer.is_empty() {
            let (front, _) = self.tx_buffer.bytes.as_slices();
            match stream.try_write(front) {
                Ok(0) => {
                    self.stream = None;
                    return;
                }
                Ok(n) => {
                    self.tx_buffer.bytes.drain(..n);
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return,
                Err(_) => {
                    self.stream = None;
                    return;
                }
            }
        }
    }

    async fn flush_async(&mut self) {
        while !self.tx_buffer.is_empty() {
            let Some(stream) = self.stream.as_ref() else {
                return;
            };
            if stream.writable().await.is_err() {
                self.stream = None;
                return;
            }
            let (front, _) = self.tx_buffer.bytes.as_slices();
            match stream.try_write(front) {
                Ok(0) => {
                    self.stream = None;
                    return;
                }
                Ok(n) => {
                    self.tx_buffer.bytes.drain(..n);
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
                Err(_) => {
                    self.stream = None;
                    return;
                }
            }
        }
    }
}

/// Deterministic in-memory test console endpoint (no process stdio or filesystem sockets).
#[cfg(test)]
pub(crate) struct TestChardev {
    pub(crate) tx: mpsc::UnboundedSender<Vec<u8>>,
    pub(crate) rx: mpsc::Receiver<Vec<u8>>,
}

/// Input event yielded by [`ChardevEndpoint::recv_rx`].
pub(crate) enum ChardevRx {
    Bytes(Vec<u8>),
    /// A new Unix socket client connected and any buffered TX output was flushed.
    ClientConnected,
}

/// Host character-device endpoint owner controlled exclusively by `vmm-main`.
///
/// `Drop` performs zero disk/socket flushing and zero `unlink` calls; clean teardown runs
/// explicitly via [`Self::shutdown_cleanly`] during `Vmm::Stopping`.
pub(crate) struct ChardevEndpoint(EndpointInner);

enum EndpointInner {
    Stdio {
        claim: StdioClaim,
        reader: StdinReader,
        tx_buffer: SerialBuffer,
    },
    Unix(UnixEndpoint),
    Null,
    #[cfg(test)]
    Test(TestChardev),
}

impl ChardevEndpoint {
    /// Constructs a host endpoint from `spec`, optionally consuming `stdio_claim` and returning
    /// any `RawTerminalGuard` separately so outer teardown always restores terminal settings.
    pub(crate) fn create(
        spec: &ConsoleEndpointSpec,
        stdio_claim: &mut Option<StdioClaim>,
    ) -> Result<(Self, Option<RawTerminalGuard>), ChardevError> {
        match spec {
            ConsoleEndpointSpec::Stdio => {
                let claim = stdio_claim
                    .take()
                    .ok_or(ChardevError::StdioAlreadyClaimed)?;
                let guard = RawTerminalGuard::enter_raw(&claim).map_err(ChardevError::Terminal)?;
                let reader = StdinReader::spawn()?;
                Ok((
                    Self(EndpointInner::Stdio {
                        claim,
                        reader,
                        tx_buffer: SerialBuffer::new(SERIAL_BUFFER_CAPACITY),
                    }),
                    Some(guard),
                ))
            }
            ConsoleEndpointSpec::Unix(path) => {
                let endpoint = UnixEndpoint::bind(path.clone())?;
                Ok((Self(EndpointInner::Unix(endpoint)), None))
            }
            ConsoleEndpointSpec::Null => Ok((Self(EndpointInner::Null), None)),
        }
    }

    #[cfg(test)]
    pub(crate) fn from_test(test: TestChardev) -> Self {
        Self(EndpointInner::Test(test))
    }

    /// Enables or pauses host RX polling (enabled only in `Guest::Running`).
    pub(crate) fn set_rx_enabled(&self, enabled: bool) {
        if let EndpointInner::Stdio { reader, .. } = &self.0 {
            reader.set_rx_enabled(enabled);
        }
    }

    /// Writes guest serial output to the host endpoint without blocking `vmm-main`.
    pub(crate) fn write_tx(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        match &mut self.0 {
            EndpointInner::Stdio { tx_buffer, .. } => {
                tx_buffer.push_slice(data);
                flush_stdout_nonblocking(tx_buffer);
            }
            EndpointInner::Unix(unix) => unix.write_bytes(data),
            EndpointInner::Null => {}
            #[cfg(test)]
            EndpointInner::Test(test) => {
                let _ = test.tx.send(data.to_vec());
            }
        }
    }

    /// Awaits host RX bytes (or a Unix client connection) while `Guest` is `Running`.
    ///
    /// Cancellation-safe when polled from `vmm-main`'s top-level `tokio::select!`.
    pub(crate) async fn recv_rx(&mut self) -> Option<ChardevRx> {
        match &mut self.0 {
            EndpointInner::Stdio { reader, .. } => reader.rx.recv().await.map(ChardevRx::Bytes),
            EndpointInner::Unix(unix) => {
                if let Some(stream) = unix.stream.as_ref() {
                    let mut buf = [0u8; 64];
                    loop {
                        if stream.readable().await.is_err() {
                            unix.stream = None;
                            return std::future::pending().await;
                        }
                        match stream.try_read(&mut buf) {
                            Ok(0) => {
                                info!("Console Unix socket client disconnected");
                                unix.stream = None;
                                return std::future::pending().await;
                            }
                            Ok(n) => return Some(ChardevRx::Bytes(buf[..n].to_vec())),
                            Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
                            Err(_) => {
                                unix.stream = None;
                                return std::future::pending().await;
                            }
                        }
                    }
                } else {
                    match unix.listener.accept().await {
                        Ok((stream, _)) => {
                            info!("Console Unix socket client connected");
                            unix.stream = Some(stream);
                            unix.flush_async().await;
                            Some(ChardevRx::ClientConnected)
                        }
                        Err(err) => {
                            warn!("console unix socket accept failed: {err}");
                            std::future::pending().await
                        }
                    }
                }
            }
            EndpointInner::Null => std::future::pending().await,
            #[cfg(test)]
            EndpointInner::Test(test) => test.rx.recv().await.map(ChardevRx::Bytes),
        }
    }

    /// Signals any helper thread to stop without blocking.
    pub(crate) fn request_stop(&self) {
        if let EndpointInner::Stdio { reader, .. } = &self.0 {
            reader.request_stop();
        }
    }

    /// Rolls back an unstarted endpoint on build failure, stopping any helper thread, unlinking a
    /// freshly bound Unix socket, and returning any claimed [`StdioClaim`].
    pub(crate) fn into_reclaimed_stdio_claim(self) -> Option<StdioClaim> {
        self.request_stop();
        match self.0 {
            EndpointInner::Stdio { claim, .. } => Some(claim),
            EndpointInner::Unix(unix) => {
                let _ = std::fs::remove_file(&unix.path);
                None
            }
            EndpointInner::Null => None,
            #[cfg(test)]
            EndpointInner::Test(_) => None,
        }
    }

    /// Performs bounded clean teardown during `Vmm::Stopping` (never called from `Drop`).
    ///
    /// Returns the reclaimed [`StdioClaim`] when applicable so a clean `Configuring` retry or
    /// shutdown releases ownership cleanly.
    pub(crate) async fn shutdown_cleanly(
        mut self,
        timeout: Option<std::time::Duration>,
    ) -> Option<StdioClaim> {
        match &mut self.0 {
            EndpointInner::Stdio {
                reader, tx_buffer, ..
            } => {
                flush_stdout_nonblocking(tx_buffer);
                reader.request_stop();
                if !reader.join_if_done() {
                    if let Some(limit) = timeout {
                        let _ = tokio::time::timeout(limit, reader.wait_done()).await;
                    } else {
                        reader.wait_done().await;
                    }
                }
            }
            EndpointInner::Unix(unix) => {
                unix.try_flush_nonblocking();
                let _ = std::fs::remove_file(&unix.path);
            }
            EndpointInner::Null => {}
            #[cfg(test)]
            EndpointInner::Test(_) => {}
        }

        match self.0 {
            EndpointInner::Stdio { claim, .. } => Some(claim),
            _ => None,
        }
    }
}

fn flush_stdout_nonblocking(buffer: &mut SerialBuffer) {
    let zero = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let stdout_fd = stdout();
    while !buffer.is_empty() {
        let mut fds = [PollFd::new(&stdout_fd, PollFlags::OUT)];
        match poll(&mut fds, Some(&zero)) {
            Ok(0) => return,
            Ok(_) if fds[0].revents().contains(PollFlags::OUT) => {}
            Ok(_) | Err(_) => return,
        }
        let (front, _) = buffer.bytes.as_slices();
        match write(stdout_fd, front) {
            Ok(0) => return,
            Ok(n) => {
                buffer.bytes.drain(..n);
            }
            Err(rustix::io::Errno::INTR) => continue,
            Err(_) => return,
        }
    }
}
