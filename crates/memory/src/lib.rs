//! Pure decision core for the guest memory subsystem.

mod geometry;
mod id;
mod pow2;

pub use crate::geometry::{
    DEFAULT_SLOT_SIZE, HostGeometry, VirtioMemConfig, VirtioMemConfigError, VirtioMemGeometry,
    slot_count, slot_range, validate_virtio_mem_config,
};
pub use crate::id::{BackingId, RegionId};
pub use crate::pow2::{InvalidPow2Error, Pow2};
