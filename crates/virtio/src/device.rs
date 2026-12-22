use std::io;
use std::os::fd::BorrowedFd;
use std::sync::Arc;

use memory::{AccessError, QsbrReader, ViewCell};
use vmm_sys_util::eventfd::EventFd;

use crate::block::{BlockBackend, BlockCore};
use crate::console::{ConsoleBackend, ConsoleCore};
use crate::transport::{Activation, DeviceDescription, DeviceKind};

/// The driver broke the rules of a queue. The device stops until it is reset.
#[derive(Debug, thiserror::Error)]
pub enum DeviceError {
    #[error("the driver does not use queue {0}")]
    NoQueue(u16),
    #[error("virtqueue: {0}")]
    Queue(#[from] virtio_queue::Error),
    #[error("the areas of the virtqueue are not in guest memory")]
    QueueOutsideMemory,
    #[error("malformed descriptor chain {head}")]
    Chain { head: u16 },
    #[error("buffer: {0}")]
    Buffer(#[source] AccessError),
}

/// What [`Core::serve_next`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    /// There may be more to do.
    Served,
    /// There is nothing to do until the driver sends a notification or [`Core::input`] is readable.
    Idle,
}

/// The host side of a device, which stays the same while drivers come and go.
pub enum Backend {
    Block(BlockBackend),
    Console(ConsoleBackend),
}

impl Backend {
    pub fn kind(&self) -> DeviceKind {
        match self {
            Self::Block(_) => DeviceKind::Block,
            Self::Console(_) => DeviceKind::Console,
        }
    }

    /// Describes the device for a [`Transport`](crate::Transport).
    pub fn description(&self) -> DeviceDescription {
        match self {
            Self::Block(disk) => disk.description(),
            Self::Console(_) => ConsoleBackend::description(),
        }
    }

    /// Makes sure that nothing the guest was told is done gets lost.
    pub fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Block(disk) => disk.flush(),
            Self::Console(console) => console.flush(),
        }
    }
}

/// Everything it takes to serve a device, and so the permission to access guest memory for it.
pub enum Core {
    Block(BlockCore),
    Console(ConsoleCore),
}

impl Core {
    /// Combines `backend` with what the driver set up, unless there is something wrong with that.
    /// `interrupts` has what to signal for each queue after using buffers.
    pub fn new(
        backend: Backend,
        activation: &Activation,
        interrupts: Vec<Option<EventFd>>,
        memory: Arc<ViewCell>,
    ) -> Result<Self, (Backend, DeviceError)> {
        let mut interrupts = interrupts.into_iter();
        let mut next_interrupt = || interrupts.next().flatten();
        match backend {
            Backend::Block(disk) => BlockCore::new(disk, activation, next_interrupt(), memory)
                .map(Self::Block)
                .map_err(|(disk, error)| (Backend::Block(disk), error)),
            Backend::Console(console) => {
                let interrupts = [next_interrupt(), next_interrupt()];
                ConsoleCore::new(console, activation, interrupts, memory)
                    .map(Self::Console)
                    .map_err(|(console, error)| (Backend::Console(console), error))
            }
        }
    }

    /// Gives up serving the device.
    pub fn into_backend(self) -> Backend {
        match self {
            Self::Block(disk) => Backend::Block(disk.into_backend()),
            Self::Console(console) => Backend::Console(console.into_backend()),
        }
    }

    /// Does the next piece of work, if there is any. Blocks for as long as I/O takes that ends by
    /// itself, during which `reader` is offline, but never waits for the other side of a console.
    ///
    /// After an error the device must not be used again until the driver resets it.
    pub fn serve_next(
        &mut self,
        reader: QsbrReader,
    ) -> (QsbrReader, Result<Progress, DeviceError>) {
        match self {
            Self::Block(disk) => disk.serve_next(reader),
            Self::Console(console) => console.serve_next(reader),
        }
    }

    /// Returns what gives an idle device something to do when it becomes readable or hangs up,
    /// besides the driver.
    pub fn input(&self) -> Option<BorrowedFd<'_>> {
        match self {
            Self::Block(_) => None,
            Self::Console(console) => console.input(),
        }
    }
}
