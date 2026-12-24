//! Guest memory subsystem: pure decision core and thin host-memory shell.
//!
//! This crate has zero KVM (`kvm-ioctls` / `kvm-bindings`) dependencies and splits strictly into
//! two internal layers:
//!
//! 1. **Pure decision layer** (`map`, `geometry`, `project`, `retire`, `validate`):
//!    zero `unsafe` and zero OS or `vm-memory` calls. Every state transition takes `&self` (or
//!    owns an immutable state value) and returns a new value, making layout planning, memslot
//!    diffing, retirement convergence, and restore validation directly amenable to property
//!    testing and formal verification.
//! 2. **Shell layer** (`backing`, `reservation`, `host`, `qsbr`, `dirty`, `lease`, `view`,
//!    `adapter`, `short_view`): owns sealed `memfd` backings, the VM-lifetime 1 GiB-aligned `PROT_NONE`
//!    reservation, production QSBR grace periods, userspace dirty bitmaps, typed read/write
//!    leases, atomic view publication, and the non-owning boot-time `vm-memory 0.18` adapter.
//!
//! # Invariants
//!
//! - **I1 (Non-overlap):** All host-placed regions and fixed architecture reservations live in a
//!   single [`primitive::RangeLedger`], guaranteeing pairwise disjointness by construction.
//! - **Zero internal redundancy:** [`MemoryMap`] stores each fact in exactly one place (GPA ranges
//!   only in `gpa_ledger`, backing specs only in `backings`, active slot bindings only in
//!   `slot_ledger`); `virtio-mem` plugged-block bitmaps belong solely to device state.
//! - **I2 (Projection consistency):** Applying [`diff_memslots`] to the prior [`project_memslots`]
//!   table yields the new projected table without overlapping intermediate states.
//! - **I4 (Guest-visible ordering):** Regions become ready in host memory and external projections
//!   before the guest is notified; removal revokes projections and drains readers before discard
//!   and guest acknowledgement.
//! - **I5 (Dirty completeness):** Every write performed while dirty tracking is active is recorded
//!   before the corresponding write lease is released.
//! - **I6 (Validated deserialization):** Deserializing [`MemoryMap`] runs ledger replay and full
//!   cross-field integrity checks before any value can exist; cross-layer restore checks produce
//!   an unforgeable [`ValidatedRestore`] proof token.
//! - **I7 (Pin safety):** Pages pinned for DMA are never discarded or reclaimed, and VFIO is
//!   mutually exclusive with `virtio-balloon`.
//! - **R2 (Lossless rollback):** Aborting retirement before crossing the discard commit point
//!   restores all already-revoked projections and republishes the target without data loss.
//! - **Retire barrier order:** [`step`] and [`observe_leases_drained`] enforce that
//!   `LeasesDrained` can only be observed after `GracePeriodPassed` (matching
//!   `QSBRLeaseOrderedObs` in `docs/specs/q5/`).

#![cfg_attr(test, allow(clippy::disallowed_methods))]

mod adapter;
mod backing;
mod dirty;
mod geometry;
mod host;
mod lease;
mod map;
mod project;
mod qsbr;
mod reservation;
mod retire;
mod short_view;
mod validate;
mod view;

pub use crate::adapter::{AdapterError, boot_guest_memory};
pub use crate::backing::{SealedMemfd, ShellError, host_page_size};
pub use crate::dirty::DirtyBitmap;
pub use crate::geometry::{
    DEFAULT_SLOT_SIZE, HostGeometry, VirtioMemConfig, VirtioMemConfigError, VirtioMemGeometry,
    slot_count, slot_range, validate_virtio_mem_config,
};
pub use crate::host::HostMemory;
pub use crate::lease::{
    GuestReadLease, GuestWriteLease, LeaseCounter, LeaseCounterRef, LeaseTable, LeasesDrained,
    RawSegment, observe_leases_drained,
};
pub use crate::map::{
    ArchReserveKind, BackingKind, BackingSpec, GpaEntry, MapError, MemoryAccess, MemoryMap,
    RegionKind, RegionRecord, SlotOwner,
};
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
pub use crate::short_view::{DirtySlice, ShortView};
pub use crate::validate::{
    RestoreValidationError, RestoreValidationInput, ValidatedRestore, VirtioMemRestoreView,
    validate_restore,
};
pub use crate::view::{
    AccessError, RetiredSnapshot, ViewCell, ViewError, ViewGuard, ViewSnapshot, VirtioMemViewInput,
};
