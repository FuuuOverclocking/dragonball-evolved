//! Pure decision core for the guest memory subsystem.

mod geometry;
mod id;
mod map;
mod pow2;
mod project;

pub use crate::geometry::{
    DEFAULT_SLOT_SIZE, HostGeometry, VirtioMemConfig, VirtioMemConfigError, VirtioMemGeometry,
    slot_count, slot_range, validate_virtio_mem_config,
};
pub use crate::id::{BackingId, RegionId};
pub use crate::map::{
    ArchReserveKind, BackingKind, BackingSpec, GpaEntry, MapError, MemoryAccess, MemoryMap,
    RegionKind, RegionRecord, SlotOwner,
};
pub use crate::pow2::{InvalidPow2Error, Pow2};
pub use crate::project::{
    ApplyError, MemslotDiff, MemslotSpec, MemslotTable, apply_memslot_diff, diff_memslots,
    project_memslots,
};
