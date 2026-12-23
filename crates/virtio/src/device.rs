use std::fs::File;
use std::io;
use std::os::fd::BorrowedFd;
use std::sync::Arc;

use memory::{AccessError, QsbrReader, ViewCell};
use primitive::Blob;
use serde::{Deserialize, Serialize};
use vmm_sys_util::eventfd::EventFd;

use crate::block::{BlockBackend, BlockCore};
use crate::console::{ConsoleBackend, ConsoleCore, ConsolePosition};
use crate::queue::QueuePosition;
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

/// The state is of another kind of device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the state is not that of a {0}")]
pub struct DeviceMismatchError(DeviceKind);

/// What a [`Backend`] keeps for the guest, besides what is in files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendState {
    Block {},
    Console { received: Blob },
}

/// How far a [`Core`] is with its queues.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CoreState(Position);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Position {
    Block(QueuePosition),
    Console(ConsolePosition),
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

    pub fn save(&self) -> BackendState {
        match self {
            Self::Block(_) => BackendState::Block {},
            Self::Console(console) => BackendState::Console {
                received: console.received(),
            },
        }
    }

    /// Has a new backend go on from `saved`.
    pub fn restore(&mut self, saved: &BackendState) -> Result<(), DeviceMismatchError> {
        match (&mut *self, saved) {
            (Self::Block(_), BackendState::Block {}) => {}
            (Self::Console(console), BackendState::Console { received }) => {
                console.set_received(received);
            }
            _ => return Err(DeviceMismatchError(self.kind())),
        }
        Ok(())
    }

    /// Returns the file with the contents of a disk.
    pub fn disk(&self) -> Option<&File> {
        match self {
            Self::Block(disk) => Some(disk.file()),
            Self::Console(_) => None,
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

    /// Returns the state of the core, and that of the backend it is made from.
    pub fn save(&self) -> (BackendState, CoreState) {
        let (backend, position) = match self {
            Self::Block(disk) => (BackendState::Block {}, Position::Block(disk.position())),
            Self::Console(console) => {
                let received = console.backend().received();
                let backend = BackendState::Console { received };
                (backend, Position::Console(console.position()))
            }
        };
        (backend, CoreState(position))
    }

    /// Has a new core go on from `saved`.
    pub fn restore(&mut self, saved: &CoreState) -> Result<(), DeviceMismatchError> {
        match (self, &saved.0) {
            (Self::Block(disk), Position::Block(position)) => disk.set_position(*position),
            (Self::Console(console), Position::Console(position)) => {
                console.set_position(position.clone());
            }
            (Self::Block(_), _) => return Err(DeviceMismatchError(DeviceKind::Block)),
            (Self::Console(_), _) => return Err(DeviceMismatchError(DeviceKind::Console)),
        }
        Ok(())
    }

    /// Returns the file with the contents of a disk.
    pub fn disk(&self) -> Option<&File> {
        match self {
            Self::Block(disk) => Some(disk.backend().file()),
            Self::Console(_) => None,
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
