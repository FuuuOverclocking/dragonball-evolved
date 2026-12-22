//! Virtio devices behind the modern PCI transport.
//!
//! [`Transport`] is what the driver sees of a device: its registers, and the rules by which the
//! driver sets the device up. It holds no other resources. What a register write asks for is
//! returned as an [`Effect`], for the caller to carry out.
//!
//! What serves the queues of a running device is a separate value, such as [`BlockCore`]. It owns
//! everything it takes to do so, and is meant to be handed to a thread that may block.

mod bar;
mod block;
mod file_io;
mod queue;
#[cfg(test)]
mod testing;
mod transport;

pub use crate::block::{BlockBackend, BlockCore, DeviceError, Progress};
pub use crate::queue::{QueueConfig, QueueConfigError};
pub use crate::transport::{
    Activation, DeviceDescription, DeviceKind, Effect, QueueSetup, Transport,
};
