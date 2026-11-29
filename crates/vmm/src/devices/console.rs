//! Single-port virtio-console with bounded nonblocking host I/O.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;

use anyhow::{Result, ensure};
use api::machine::ConsoleConfig;
use serde::{Deserialize, Serialize};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

use super::queue::Chain;

pub const BUFFER_LIMIT: usize = 1 << 20;
const HOST_BUDGET: usize = 65536;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsoleRecord {
    pub input: VecDeque<u8>,
    pub output: VecDeque<u8>,
}

impl ConsoleRecord {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.input.len() <= BUFFER_LIMIT && self.output.len() <= BUFFER_LIMIT,
            "console buffer exceeds limit"
        );
        Ok(())
    }
}

pub(super) struct Console {
    pub record: ConsoleRecord,
    host: Host,
    cleanup: Option<EndpointCleanup>,
}

pub(super) enum Host {
    Stdio {
        input: File,
        output: File,
        input_closed: bool,
        output_closed: bool,
    },
    Unix {
        listener: UnixListener,
        client: Option<UnixClient>,
    },
    #[cfg(test)]
    Detached,
}

pub(super) struct UnixClient {
    stream: UnixStream,
    read: ReadState,
}

enum ReadState {
    ReadOpen,
    ReadClosed,
}

/// Endpoint ownership, independent of listener/client fd ownership. Dropping
/// this value discards authority without unlinking; only explicit cleanup does I/O.
pub(super) struct EndpointCleanup {
    path: PathBuf,
    identity: (u64, u64),
}

impl EndpointCleanup {
    pub fn finish(self) -> io::Result<()> {
        // Never unlink a replacement socket belonging to somebody else.
        match std::fs::symlink_metadata(&self.path) {
            Ok(metadata) if (metadata.dev(), metadata.ino()) == self.identity => {
                std::fs::remove_file(self.path)
            }
            Ok(_) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

impl Console {
    pub fn open(config: &ConsoleConfig, record: ConsoleRecord) -> Result<Self> {
        record.validate()?;
        let mut cleanup = None;
        let host = match config {
            ConsoleConfig::Stdio => {
                // Opening proc fd links creates independent open descriptions. Do not set
                // O_NONBLOCK on inherited descriptors shared with the caller's process.
                let input = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
                    .open("/proc/self/fd/0")?;
                let output = OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
                    .open("/proc/self/fd/1")?;
                Host::Stdio {
                    input,
                    output,
                    input_closed: false,
                    output_closed: false,
                }
            }
            ConsoleConfig::Unix(path) => {
                let listener = UnixListener::bind(path)?;
                let metadata = std::fs::symlink_metadata(path)?;
                let endpoint = EndpointCleanup {
                    path: path.clone(),
                    identity: (metadata.dev(), metadata.ino()),
                };
                if let Err(error) = listener.set_nonblocking(true) {
                    let _ = endpoint.finish();
                    return Err(error.into());
                }
                cleanup = Some(endpoint);
                Host::Unix {
                    listener,
                    client: None,
                }
            }
        };
        Ok(Self {
            record,
            host,
            cleanup,
        })
    }

    #[cfg(test)]
    pub fn detached() -> Self {
        Self {
            record: ConsoleRecord::default(),
            host: Host::Detached,
            cleanup: None,
        }
    }

    pub fn take_cleanup(&mut self) -> Option<EndpointCleanup> {
        self.cleanup.take()
    }

    #[cfg(test)]
    pub fn stop(mut self) -> io::Result<()> {
        let cleanup = self.take_cleanup();
        drop(self);
        if let Some(cleanup) = cleanup {
            cleanup.finish()?;
        }
        Ok(())
    }

    pub fn config(&self) -> Vec<u8> {
        // No SIZE or MULTIPORT features: the guest uses the mandatory RX/TX pair.
        vec![0; 12]
    }

    /// RX buffers remain available until input arrives, without requiring another notify.
    pub fn receive(&mut self, memory: &GuestMemoryMmap, chain: &Chain) -> Result<Option<u32>> {
        let capacity = chain.directional(true)?;
        if capacity == 0 {
            return Ok(Some(0));
        }
        if self.record.input.is_empty() {
            return Ok(None);
        }
        let mut written = 0usize;
        for d in &chain.descriptors {
            let count = d.len.min(self.record.input.len());
            if count == 0 {
                continue;
            }
            let buffer: Vec<_> = self.record.input.iter().take(count).copied().collect();
            memory.write_slice(&buffer, GuestAddress(d.addr))?;
            self.record.input.drain(..count);
            written += count;
            if self.record.input.is_empty() {
                break;
            }
        }
        Ok(Some(written as u32))
    }

    pub fn transmit(&mut self, memory: &GuestMemoryMmap, chain: &Chain) -> Result<Option<u32>> {
        let count = chain.directional(false)?;
        ensure!(count <= BUFFER_LIMIT, "console TX chain too large");
        if count > BUFFER_LIMIT - self.record.output.len() {
            return Ok(None);
        }
        let mut buffer = vec![0; count];
        let mut cursor = 0;
        for d in &chain.descriptors {
            memory.read_slice(&mut buffer[cursor..cursor + d.len], GuestAddress(d.addr))?;
            cursor += d.len;
        }
        self.record.output.extend(buffer);
        // TX descriptors are device-readable; used.len counts only device-written bytes.
        Ok(Some(0))
    }

    /// poll(0) + O_NONBLOCK bounds every host operation. The owning worker sleeps on
    /// a condvar between passes, so pause/drop never wait for a client or terminal.
    pub fn poll_host(&mut self) -> io::Result<()> {
        match &mut self.host {
            Host::Stdio {
                input,
                output,
                input_closed,
                output_closed,
            } => {
                if !*input_closed
                    && self.record.input.len() < BUFFER_LIMIT
                    && ready(input.as_raw_fd(), libc::POLLIN)?
                {
                    *input_closed = !read_input(input, &mut self.record.input)?;
                }
                if !*output_closed
                    && !self.record.output.is_empty()
                    && ready(output.as_raw_fd(), libc::POLLOUT)?
                {
                    *output_closed = !write_output(output, &mut self.record.output)?;
                }
                if *output_closed {
                    // An irrecoverably closed stdio sink must not stall the guest forever.
                    self.record.output.clear();
                }
            }
            Host::Unix {
                listener, client, ..
            } => {
                if client.is_none() {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            stream.set_nonblocking(true)?;
                            *client = Some(UnixClient {
                                stream,
                                read: ReadState::ReadOpen,
                            });
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(e) => return Err(e),
                    }
                }
                if let Some(connection) = client {
                    let mut events = 0;
                    if matches!(connection.read, ReadState::ReadOpen)
                        && self.record.input.len() < BUFFER_LIMIT
                    {
                        events |= libc::POLLIN;
                    }
                    if !self.record.output.is_empty() {
                        events |= libc::POLLOUT;
                    }
                    // POLLHUP is reported even with no RX/TX interest, so a fully
                    // closed client cannot prevent reconnection while TX is idle.
                    let revents = poll_events(connection.stream.as_raw_fd(), events)?;
                    if revents & libc::POLLIN != 0
                        && !read_input(&mut connection.stream, &mut self.record.input)?
                    {
                        // RX EOF does not close TX: the peer may still read output.
                        connection.read = ReadState::ReadClosed;
                    }
                    let mut connected = revents & (libc::POLLERR | libc::POLLHUP) == 0;
                    if connected && revents & libc::POLLOUT != 0 {
                        connected = write_output(&mut connection.stream, &mut self.record.output)?;
                    }
                    if !connected {
                        // Retain unsent output for the next client.
                        *client = None;
                    }
                }
            }
            #[cfg(test)]
            Host::Detached => {}
        }
        Ok(())
    }
}

fn ready(fd: RawFd, events: i16) -> io::Result<bool> {
    Ok(poll_events(fd, events)? & (events | libc::POLLERR | libc::POLLHUP) != 0)
}

fn poll_events(fd: RawFd, events: i16) -> io::Result<i16> {
    let mut pollfd = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    // SAFETY: one initialized pollfd is valid for the entire syscall; timeout is zero.
    let result = unsafe { libc::poll(&mut pollfd, 1, 0) };
    if result < 0 {
        let e = io::Error::last_os_error();
        if e.kind() == io::ErrorKind::Interrupted {
            return Ok(0);
        }
        return Err(e);
    }
    Ok(pollfd.revents)
}

fn read_input(input: &mut impl Read, queue: &mut VecDeque<u8>) -> io::Result<bool> {
    let mut buffer = [0; HOST_BUDGET];
    let count = buffer.len().min(BUFFER_LIMIT - queue.len());
    match input.read(&mut buffer[..count]) {
        Ok(0) => Ok(false),
        Ok(n) => {
            queue.extend(&buffer[..n]);
            Ok(true)
        }
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) =>
        {
            Ok(true)
        }
        Err(_) => Ok(false),
    }
}

fn write_output(output: &mut impl Write, queue: &mut VecDeque<u8>) -> io::Result<bool> {
    let (front, _) = queue.as_slices();
    match output.write(&front[..front.len().min(HOST_BUDGET)]) {
        Ok(0) => Ok(false),
        Ok(n) => {
            queue.drain(..n);
            Ok(true)
        }
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) =>
        {
            Ok(true)
        }
        Err(_) => Ok(false),
    }
}
