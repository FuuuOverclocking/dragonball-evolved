//! Shell owner of host memory backings and the VM-lifetime virtual address reservation.

use std::collections::BTreeMap;
use std::ffi::{CStr, CString};
use std::ptr::NonNull;

use primitive::{Gpa, GpaRange};
use rustix::mm::ProtFlags;

use crate::backing::{SealedMemfd, ShellError, host_page_size};
use crate::id::{BackingId, RegionId};
use crate::map::{BackingKind, BackingSpec, MemoryAccess, MemoryMap, RegionKind, RegionRecord};
use crate::project::MemslotSpec;
use crate::reservation::Reservation;

#[derive(Debug, Clone, Copy)]
struct MappedRegion {
    range: GpaRange,
    kind: RegionKind,
    access: MemoryAccess,
    backing: BackingId,
    backing_offset: u64,
}

/// Shell owner of all host memory backings (`SealedMemfd`) and the VM-lifetime [`Reservation`].
///
/// # Drop Order Contract (VA Lifetime)
///
/// Every consumer holding raw HVAs derived from [`HostMemory`] -- including `KvmVm`, blocking or
/// `io_uring` I/O engines, `GuestMemoryMmap` boot adapters, and any `ViewCell` readers -- MUST be
/// stopped, drained, and dropped **before** `HostMemory` is dropped.
///
/// Internally, Rust drops struct fields in declaration order: `backings` (closing backing fds)
/// drops before `reservation` (executing the single VM-teardown `munmap`). Closing a `memfd` fd
/// does not invalidate active `mmap` mappings, and releasing `reservation` last keeps the VA range
/// intact until teardown completes.
#[derive(Debug)]
pub struct HostMemory {
    backings: BTreeMap<BackingId, SealedMemfd>,
    mapped: BTreeMap<RegionId, MappedRegion>,
    reservation: Reservation,
}

impl HostMemory {
    /// Creates a new [`HostMemory`] with a 1 GiB-aligned `PROT_NONE` reservation of `gpa_limit`
    /// bytes.
    pub fn new(gpa_limit: u64) -> Result<Self, ShellError> {
        let reservation = Reservation::new(gpa_limit)?;
        Ok(Self {
            backings: BTreeMap::new(),
            mapped: BTreeMap::new(),
            reservation,
        })
    }

    /// Returns the reserved GPA limit in bytes.
    pub const fn gpa_limit(&self) -> u64 {
        self.reservation.len()
    }

    /// Returns the 1 GiB-aligned reservation base (`GPA 0`).
    pub const fn reservation_base(&self) -> NonNull<u8> {
        self.reservation.base()
    }

    /// Allocates and registers a host backing object matching `spec`.
    ///
    /// Currently only [`BackingKind::SealedMemfd`] with `page_size == host_page_size()` is
    /// supported; `File` backings and hugetlbfs return [`ShellError::Unsupported`].
    pub fn create_backing(
        &mut self,
        id: BackingId,
        spec: &BackingSpec,
        name: &CStr,
    ) -> Result<(), ShellError> {
        if self.backings.contains_key(&id) {
            return Err(ShellError::BackingAlreadyExists(id));
        }
        if spec.kind != BackingKind::SealedMemfd {
            return Err(ShellError::Unsupported(
                "only SealedMemfd backing is currently supported",
            ));
        }
        if spec.page_size != host_page_size() {
            return Err(ShellError::Unsupported(
                "backing page size must match host page size (hugetlbfs not yet supported)",
            ));
        }
        let memfd = SealedMemfd::create(name, spec.size)?;
        self.backings.insert(id, memfd);
        Ok(())
    }

    /// Returns a reference to an allocated backing object by ID.
    pub fn backing(&self, id: BackingId) -> Option<&SealedMemfd> {
        self.backings.get(&id)
    }

    /// Maps `record` into `range` inside the reservation via `MAP_SHARED | MAP_FIXED`.
    pub fn map_region(
        &mut self,
        range: GpaRange,
        record: &RegionRecord,
    ) -> Result<NonNull<u8>, ShellError> {
        if self.mapped.contains_key(&record.id) {
            return Err(ShellError::AlreadyMapped(record.id));
        }
        for (&existing, mapped) in &self.mapped {
            if mapped.range.overlaps(&range) {
                return Err(ShellError::RegionOverlap { existing, range });
            }
        }
        let backing = self
            .backings
            .get(&record.backing)
            .ok_or(ShellError::BackingMissing(record.backing))?;
        if !record
            .backing_offset
            .checked_add(range.len())
            .is_some_and(|end| end <= backing.size())
        {
            return Err(ShellError::OutOfBacking {
                offset: record.backing_offset,
                len: range.len(),
                backing_size: backing.size(),
            });
        }

        let prot = match record.access {
            MemoryAccess::ReadOnly => ProtFlags::READ,
            MemoryAccess::ReadWrite => ProtFlags::READ | ProtFlags::WRITE,
        };

        // SAFETY: `range` does not overlap any existing mapped region (it is currently `PROT_NONE`),
        // and `backing` is a sealed `memfd` verified to cover `[backing_offset, +range.len())`.
        let ptr = unsafe {
            self.reservation
                .map_fd_fixed(range, backing.fd(), record.backing_offset, prot)
        }?;

        self.mapped.insert(
            record.id,
            MappedRegion {
                range,
                kind: record.kind,
                access: record.access,
                backing: record.backing,
                backing_offset: record.backing_offset,
            },
        );
        Ok(ptr)
    }

    /// Restores a departing non-RAM device region (`Pmem` or `Firmware`) to `PROT_NONE` inside the
    /// reservation.
    ///
    /// RAM regions (`Ram`, `Dimm`, `VirtioMem`) are never unmapped at runtime and return
    /// [`ShellError::RamUnmapForbidden`]; reclaim their pages in place with [`Self::punch_hole`].
    ///
    /// # Safety
    ///
    /// The caller must have completed the retire barrier for `id` (all external projections
    /// revoked, QSBR grace period passed, and all in-flight leases drained) before unmapping.
    pub unsafe fn unmap_region(&mut self, id: RegionId) -> Result<(), ShellError> {
        let entry = self
            .mapped
            .get(&id)
            .copied()
            .ok_or(ShellError::RegionNotMapped(id))?;
        match entry.kind {
            RegionKind::Ram | RegionKind::Dimm | RegionKind::VirtioMem { .. } => {
                return Err(ShellError::RamUnmapForbidden(id));
            }
            RegionKind::Pmem | RegionKind::Firmware => {}
        }

        // SAFETY: Caller guarantees the retire barrier has completed for `id`.
        unsafe { self.reservation.restore_none(entry.range) }?;
        self.mapped.remove(&id);
        Ok(())
    }

    /// Realizes all regions present in `map`, creating any referenced backings and mapping any
    /// unmapped regions. Already-created backings and already-mapped regions with matching range
    /// are kept as-is.
    pub fn realize(&mut self, map: &MemoryMap) -> Result<(), ShellError> {
        for (range, record) in map.regions() {
            if !self.backings.contains_key(&record.backing) {
                let spec = map
                    .backing(record.backing)
                    .ok_or(ShellError::BackingMissing(record.backing))?;
                let name = CString::new(format!("db-backing-{}", record.backing.raw()))
                    .expect("formatted backing name contains no interior NUL");
                self.create_backing(record.backing, spec, &name)?;
            }
            if let Some(existing) = self.mapped.get(&record.id) {
                if existing.range != range
                    || existing.backing != record.backing
                    || existing.backing_offset != record.backing_offset
                    || existing.access != record.access
                    || existing.kind != record.kind
                {
                    return Err(ShellError::AlreadyMapped(record.id));
                }
            } else {
                self.map_region(range, record)?;
            }
        }
        Ok(())
    }

    /// Returns `true` if `id` is currently mapped in this host reservation.
    pub fn is_mapped(&self, id: RegionId) -> bool {
        self.mapped.contains_key(&id)
    }

    /// Returns the mapped GPA range for `id`, if currently mapped.
    pub fn mapped_range(&self, id: RegionId) -> Option<GpaRange> {
        self.mapped.get(&id).map(|m| m.range)
    }

    /// Translates `gpa` into the reservation (`base + gpa`), returning `None` if out of bounds.
    ///
    /// Note that an HVA within the reservation may still point to `PROT_NONE` if no region is
    /// mapped at `gpa`; callers must check the region mapping (or use [`Self::memslot_host_addr`]
    /// / `ViewGuard`).
    pub fn hva(&self, gpa: Gpa) -> Option<NonNull<u8>> {
        self.reservation.hva(gpa)
    }

    /// Returns the HVA for `spec.range.start()` if and only if an already-mapped region covers
    /// `spec.range` with the exact matching `spec.backing` and `spec.backing_offset`.
    pub fn memslot_host_addr(&self, spec: &MemslotSpec) -> Option<NonNull<u8>> {
        let covered = self.mapped.values().any(|m| {
            if m.backing != spec.backing || !m.range.contains_range(&spec.range) {
                return false;
            }
            let delta = spec.range.start().raw() - m.range.start().raw();
            m.backing_offset.checked_add(delta) == Some(spec.backing_offset)
        });
        if !covered {
            return None;
        }
        self.reservation.hva_range(spec.range)
    }

    /// Punches a hole in `[offset, offset + len)` of `backing`, releasing host pages in place
    /// while leaving the virtual mapping intact.
    pub fn punch_hole(&self, backing: BackingId, offset: u64, len: u64) -> Result<(), ShellError> {
        let memfd = self
            .backings
            .get(&backing)
            .ok_or(ShellError::BackingMissing(backing))?;
        memfd.punch_hole(offset, len)
    }
}
