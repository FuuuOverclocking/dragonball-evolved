//! Virtio devices behind the modern PCI transport.
//!
//! [`Transport`] is what the driver sees of a device: its registers, and the rules by which the
//! driver sets the device up. It holds no other resources. What a register write asks for is
//! returned as an [`Effect`], for the caller to carry out.

mod bar;
mod queue;
mod transport;

pub use crate::queue::{QueueConfig, QueueConfigError};
pub use crate::transport::{
    Activation, DeviceDescription, DeviceKind, Effect, QueueSetup, Transport,
};
