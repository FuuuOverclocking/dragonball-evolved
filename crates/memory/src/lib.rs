//! Guest memory subsystem: pure decision core and thin host-memory shell.

mod backing;
mod dirty;
mod geometry;
mod host;
mod id;
mod lease;
mod map;
mod pow2;
mod project;
mod qsbr;
mod reservation;
mod retire;
mod validate;
mod view;

pub use crate::backing::{SealedMemfd, ShellError, host_page_size};
pub use crate::dirty::DirtyBitmap;
pub use crate::geometry::{
    DEFAULT_SLOT_SIZE, HostGeometry, VirtioMemConfig, VirtioMemConfigError, VirtioMemGeometry,
    slot_count, slot_range, validate_virtio_mem_config,
};
pub use crate::host::HostMemory;
pub use crate::id::{BackingId, RegionId};
pub use crate::lease::{
    GuestReadLease, GuestWriteLease, LeaseCounter, LeaseCounterRef, LeaseTable, LeasesDrained,
    RawSegment, observe_leases_drained,
};
pub use crate::map::{
    ArchReserveKind, BackingKind, BackingSpec, GpaEntry, MapError, MemoryAccess, MemoryMap,
    RegionKind, RegionRecord, SlotOwner,
};
pub use crate::pow2::{InvalidPow2Error, Pow2};
pub use crate::project::{
    ApplyError, MemslotDiff, MemslotSpec, MemslotTable, apply_memslot_diff, diff_memslots,
    project_memslots,
};
pub use crate::qsbr::{
    GracePeriodPassed, GraceTicket, Lagging, OnlineReader, QsbrDomain, QsbrError, QsbrReader,
};
pub use crate::reservation::Reservation;
pub use crate::retire::{
    Action, Fact, GraceProgress, OnViolation, Projection, RetireError, RetireRequest, RetireState,
    RetireStateKind, RetireTarget, begin, step,
};
pub use crate::validate::{
    RestoreValidationError, RestoreValidationInput, ValidatedRestore, VirtioMemRestoreView,
    validate_restore,
};
pub use crate::view::{
    AccessError, RetiredSnapshot, ViewCell, ViewError, ViewGuard, ViewSnapshot, VirtioMemViewInput,
};
