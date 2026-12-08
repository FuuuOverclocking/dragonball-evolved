//! Thin boot-time `vm-memory 0.18` compatibility adapter for `linux-loader`.
//!
//! Runtime device accesses must use [`crate::OnlineReader::view`], [`crate::GuestReadLease`], and
//! [`crate::GuestWriteLease`] rather than `vm-memory`'s `GuestMemoryMmap`. A short-lived
//! `vm_memory::GuestMemory` adapter for `virtio-queue` will be added here once the `virtio` crate
//! lands.

use rustix::mm::{MapFlags, ProtFlags};
use vm_memory::mmap::MmapRegionError;
use vm_memory::{
    GuestAddress, GuestMemoryMmap, GuestRegionCollectionError, GuestRegionMmap, MmapRegion,
};

use crate::host::HostMemory;
use crate::id::RegionId;
use crate::map::{MemoryAccess, MemoryMap, RegionKind};

/// Errors returned by [`boot_guest_memory`].
#[derive(Debug, thiserror::Error)]
pub enum AdapterError {
    #[error("boot region {0:?} is not mapped in HostMemory")]
    RegionNotMapped(RegionId),
    #[error("boot region {region:?} length {len} overflows usize")]
    RegionSizeOverflow { region: RegionId, len: u64 },
    #[error("boot region {0:?} GPA + length overflows u64")]
    InvalidGuestRange(RegionId),
    #[error("vm-memory MmapRegion construction failed: {0}")]
    MmapRegion(#[from] MmapRegionError),
    #[error("vm-memory GuestMemoryMmap construction failed: {0}")]
    Collection(#[from] GuestRegionCollectionError),
}

/// Builds a non-owning boot-time [`GuestMemoryMmap`] view over all mapped `Ram` and `Firmware`
/// regions in `map` for `linux-loader`.
///
/// Each region is constructed via [`MmapRegion::build_raw`] (`owned == false`), so dropping the
/// returned [`GuestMemoryMmap`] never calls `munmap` on [`HostMemory`]'s reservation.
///
/// # Safety
///
/// - `host` MUST outlive the returned [`GuestMemoryMmap`] and any `GuestRegionMmap` or
///   `VolatileSlice` cloned or derived from it.
/// - No `Firmware` region included in the returned view may be unmapped (`HostMemory::unmap_region`)
///   while the returned [`GuestMemoryMmap`] is still alive (`Ram` regions are never unmapped at
///   runtime; reclaim punches holes instead).
/// - Intended strictly for single-threaded boot loading before vCPUs start; this view performs no
///   userspace dirty-bitmap tracking and no QSBR synchronization.
pub unsafe fn boot_guest_memory(
    host: &HostMemory,
    map: &MemoryMap,
) -> Result<GuestMemoryMmap<()>, AdapterError> {
    let mut regions = Vec::new();
    let flags = MapFlags::SHARED.bits().cast_signed();

    for (range, record) in map.regions() {
        if !matches!(record.kind, RegionKind::Ram | RegionKind::Firmware) {
            continue;
        }
        if host.mapped_range(record.id) != Some(range) {
            return Err(AdapterError::RegionNotMapped(record.id));
        }
        let hva = host
            .hva(range.start())
            .ok_or(AdapterError::RegionNotMapped(record.id))?;
        let len = usize::try_from(range.len()).map_err(|_| AdapterError::RegionSizeOverflow {
            region: record.id,
            len: range.len(),
        })?;
        let prot = match record.access {
            MemoryAccess::ReadOnly => ProtFlags::READ.bits().cast_signed(),
            MemoryAccess::ReadWrite => (ProtFlags::READ | ProtFlags::WRITE).bits().cast_signed(),
        };

        // SAFETY: `hva..hva + len` is a page-aligned, already-mapped region inside `host`'s
        // reservation; `build_raw` sets `owned = false`, and the caller guarantees `host` outlives
        // the returned `GuestMemoryMmap`.
        let mmap_region = unsafe { MmapRegion::<()>::build_raw(hva.as_ptr(), len, prot, flags) }?;
        debug_assert!(!mmap_region.owned());

        let guest_region = GuestRegionMmap::new(mmap_region, GuestAddress(range.start().raw()))
            .ok_or(AdapterError::InvalidGuestRange(record.id))?;
        regions.push(guest_region);
    }

    Ok(GuestMemoryMmap::from_regions(regions)?)
}

#[cfg(test)]
mod tests {
    use core::num::NonZeroU64;

    use primitive::{Gpa, GpaRange};
    use vm_memory::{Bytes, GuestAddress, GuestMemoryBackend};

    use super::boot_guest_memory;
    use crate::backing::host_page_size;
    use crate::host::HostMemory;
    use crate::id::{BackingId, RegionId};
    use crate::map::{BackingKind, BackingSpec, MemoryAccess, MemoryMap, RegionKind, RegionRecord};

    #[test]
    fn boot_guest_memory_writes_alias_host_hva_and_drop_does_not_unmap() {
        let page = host_page_size();
        let p = page.get();

        let b0 = BackingId::new(0);
        let ram_id = RegionId::new(1);
        let vmem_id = RegionId::new(2);
        let ram_range = GpaRange::from_start_len(Gpa::new(2 * p), 4 * p).unwrap();
        let vmem_range = GpaRange::from_start_len(Gpa::new(8 * p), 2 * p).unwrap();

        let map = MemoryMap::new()
            .add_backing(
                b0,
                BackingSpec {
                    size: 6 * p,
                    page_size: page,
                    kind: BackingKind::SealedMemfd,
                },
            )
            .unwrap()
            .add_region(
                ram_range,
                RegionRecord {
                    id: ram_id,
                    kind: RegionKind::Ram,
                    backing: b0,
                    backing_offset: 0,
                    access: MemoryAccess::ReadWrite,
                },
            )
            .unwrap()
            .add_region(
                vmem_range,
                RegionRecord {
                    id: vmem_id,
                    kind: RegionKind::VirtioMem {
                        slot_size: NonZeroU64::new(2 * p).unwrap(),
                    },
                    backing: b0,
                    backing_offset: 4 * p,
                    access: MemoryAccess::ReadWrite,
                },
            )
            .unwrap();

        let mut host = HostMemory::new(16 * p).unwrap();
        host.realize(&map).unwrap();

        let test_gpa = Gpa::new(2 * p + 0x100);
        let payload = [0xde_u8, 0xad, 0xbe, 0xef, 0x12, 0x34, 0x56, 0x78];

        {
            // SAFETY: `host` strictly outlives `boot_mem`, and no region is unmapped while active.
            let boot_mem = unsafe { boot_guest_memory(&host, &map) }.unwrap();
            // Only `Ram` (and `Firmware`) regions enter the boot view; `VirtioMem` is excluded.
            assert_eq!(boot_mem.num_regions(), 1);
            boot_mem
                .write_slice(&payload, GuestAddress(test_gpa.raw()))
                .unwrap();

            let mut readback = [0_u8; 8];
            let hva = host.hva(test_gpa).unwrap();
            for (i, slot) in readback.iter_mut().enumerate() {
                // SAFETY: `test_gpa + i` lies inside the mapped RAM region.
                *slot = unsafe { hva.as_ptr().add(i).read_volatile() };
            }
            assert_eq!(readback, payload);
        }

        // Dropping `boot_mem` must NOT have unmapped the reservation: HVA remains readable.
        let hva = host.hva(test_gpa).unwrap();
        // SAFETY: `host` still owns the intact mapping at `test_gpa`.
        let first_byte = unsafe { hva.as_ptr().read_volatile() };
        assert_eq!(first_byte, 0xde);
    }
}
