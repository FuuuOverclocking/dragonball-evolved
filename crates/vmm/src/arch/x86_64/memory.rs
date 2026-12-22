//! Pure x86_64 guest RAM layout planner backed by `memory::MemoryMap`.
//!
//! Guest RAM uses a single `SealedMemfd` backing split across the 32-bit MMIO hole when larger
//! than 3 GiB:
//! - Low RAM covers `[0, min(size, MMIO32_START))` at `backing_offset = 0`.
//! - Optional high RAM covers `[RAM_64BIT_START, RAM_64BIT_START + (size - 3 GiB))` at
//!   `backing_offset = 3 GiB`.
//!
//! The low boot area `[EBDA_START, HIGH_MEM_START)` remains mapped inside the low RAM region so
//! boot tables (MP / ACPI) can live there under a single KVM memslot; it is marked reserved only
//! in the PVH memory map passed to the guest kernel. Fixed architecture reservations across
//! `[MMIO32_START, RAM_64BIT_START)` are always recorded in the GPA ledger so dynamic placements
//! can never overlap them.

use std::ops::RangeInclusive;

use memory::{
    ArchReserveKind, BackingKind, BackingSpec, MapError, MemoryAccess, MemoryMap, RegionKind,
    RegionRecord,
};
use primitive::{BackingId, Gpa, GpaRange, MemslotId, Pow2, RegionId};

use crate::arch::x86_64::layout::{
    AMD_HT_HOLE_START, KVM_IDENTITY_MAP_SIZE, KVM_IDENTITY_MAP_START, KVM_TSS_SIZE, KVM_TSS_START,
    MMIO32_START, PCI_ECAM_SIZE, PCI_ECAM_START, PCI_MMIO32_SIZE, PCI_MMIO32_START,
    RAM_64BIT_START,
};

/// Backing ID assigned to the primary guest RAM `SealedMemfd`.
pub(crate) const GUEST_RAM_BACKING: BackingId = BackingId::new(0);

/// Region ID assigned to guest RAM below the 32-bit MMIO hole.
pub(crate) const LOW_RAM: RegionId = RegionId::new(0);

/// Region ID assigned to guest RAM above 4 GiB when guest RAM exceeds 3 GiB.
pub(crate) const HIGH_RAM: RegionId = RegionId::new(1);

/// Minimum supported guest RAM size (16 MiB).
pub(crate) const MIN_GUEST_RAM: u64 = 16 << 20;

/// Maximum guest RAM size whose high region stays at or below `AMD_HT_HOLE_START`.
pub(crate) const MAX_GUEST_RAM: u64 =
    MMIO32_START.raw() + (AMD_HT_HOLE_START.raw() - RAM_64BIT_START.raw());

/// Candidate KVM memslot IDs reserved for boot-time RAM regions.
pub(crate) const fn boot_slot_candidates() -> RangeInclusive<MemslotId> {
    MemslotId::new(0)..=MemslotId::new(255)
}

/// Errors returned while planning an x86_64 guest RAM layout.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum LayoutError {
    #[error("guest RAM size {size} bytes is below minimum {min} bytes")]
    TooSmall { size: u64, min: u64 },
    #[error("guest RAM size {size} bytes is not aligned to host page size {page} bytes")]
    Unaligned { size: u64, page: u64 },
    #[error("guest RAM size {size} bytes exceeds maximum {max} bytes")]
    TooLarge { size: u64, max: u64 },
    #[error("memory map error: {0}")]
    Map(#[from] MapError),
}

/// Plans a pure, validated x86_64 boot [`MemoryMap`] for `size` bytes of guest RAM.
pub(crate) fn plan_guest_ram(size: u64, page: Pow2) -> Result<MemoryMap, LayoutError> {
    if size < MIN_GUEST_RAM {
        return Err(LayoutError::TooSmall {
            size,
            min: MIN_GUEST_RAM,
        });
    }
    if !page.is_aligned(size) {
        return Err(LayoutError::Unaligned {
            size,
            page: page.get(),
        });
    }
    if size > MAX_GUEST_RAM {
        return Err(LayoutError::TooLarge {
            size,
            max: MAX_GUEST_RAM,
        });
    }

    let idmap_end = KVM_IDENTITY_MAP_START.raw() + KVM_IDENTITY_MAP_SIZE;
    let tss_end = KVM_TSS_START.raw() + KVM_TSS_SIZE;
    debug_assert_eq!(idmap_end, KVM_TSS_START.raw());
    debug_assert!(tss_end <= RAM_64BIT_START.raw());

    let map = MemoryMap::new().add_backing(
        GUEST_RAM_BACKING,
        BackingSpec {
            size,
            page_size: page,
            kind: BackingKind::SealedMemfd,
        },
    )?;

    let low_size = size.min(MMIO32_START.raw());
    let low_range = GpaRange::from_start_len(0.into(), low_size).expect("low RAM range valid");
    let map = map.add_region(
        low_range,
        RegionRecord {
            id: LOW_RAM,
            kind: RegionKind::Ram,
            backing: GUEST_RAM_BACKING,
            backing_offset: 0,
            access: MemoryAccess::ReadWrite,
        },
    )?;
    let (map, _) = map.attach_region_slot(LOW_RAM, boot_slot_candidates())?;

    let map = reserve_32bit_hole(map, tss_end)?;

    if size > MMIO32_START.raw() {
        let high_size = size - MMIO32_START.raw();
        let high_range =
            GpaRange::from_start_len(RAM_64BIT_START, high_size).expect("high RAM range valid");
        let map = map.add_region(
            high_range,
            RegionRecord {
                id: HIGH_RAM,
                kind: RegionKind::Ram,
                backing: GUEST_RAM_BACKING,
                backing_offset: MMIO32_START.raw(),
                access: MemoryAccess::ReadWrite,
            },
        )?;
        let (map, _) = map.attach_region_slot(HIGH_RAM, boot_slot_candidates())?;
        Ok(map)
    } else {
        Ok(map)
    }
}

fn reserve_32bit_hole(map: MemoryMap, tss_end: u64) -> Result<MemoryMap, LayoutError> {
    let pci_mmio32 =
        GpaRange::from_start_len(PCI_MMIO32_START, PCI_MMIO32_SIZE).expect("PCI BAR window valid");
    let pci_ecam =
        GpaRange::from_start_len(PCI_ECAM_START, PCI_ECAM_SIZE).expect("PCI ECAM window valid");
    let pci_end = PCI_ECAM_START.raw() + PCI_ECAM_SIZE;
    let hole_below =
        GpaRange::from_start_len(Gpa::new(pci_end), KVM_IDENTITY_MAP_START.raw() - pci_end)
            .expect("lower 32-bit MMIO hole non-empty");
    let idmap = GpaRange::from_start_len(KVM_IDENTITY_MAP_START, KVM_IDENTITY_MAP_SIZE)
        .expect("KVM identity map range valid");
    let tss = GpaRange::from_start_len(KVM_TSS_START, KVM_TSS_SIZE).expect("KVM TSS range valid");
    let hole_above = GpaRange::from_start_len(Gpa::new(tss_end), RAM_64BIT_START.raw() - tss_end)
        .expect("upper 32-bit MMIO hole non-empty");

    let map = map.reserve_arch(pci_mmio32, ArchReserveKind::PciMmio32)?;
    let map = map.reserve_arch(pci_ecam, ArchReserveKind::PciEcam)?;
    let map = map.reserve_arch(hole_below, ArchReserveKind::Mmio32Hole)?;
    let map = map.reserve_arch(idmap, ArchReserveKind::KvmIdentityMap)?;
    let map = map.reserve_arch(tss, ArchReserveKind::KvmTss)?;
    let map = map.reserve_arch(hole_above, ArchReserveKind::Mmio32Hole)?;
    Ok(map)
}

#[cfg(test)]
mod tests {

    use primitive::{GpaRange, Pow2, RegionId};

    use super::{
        GUEST_RAM_BACKING, HIGH_RAM, LOW_RAM, LayoutError, MAX_GUEST_RAM, MIN_GUEST_RAM,
        plan_guest_ram,
    };
    use crate::arch::x86_64::layout::{
        AMD_HT_HOLE_START, KVM_IDENTITY_MAP_SIZE, KVM_IDENTITY_MAP_START, KVM_TSS_SIZE,
        KVM_TSS_START, MMIO32_START, PCI_ECAM_SIZE, PCI_ECAM_START, PCI_MMIO32_SIZE,
        PCI_MMIO32_START, RAM_64BIT_START,
    };

    const PAGE_4K: Pow2 = Pow2::new(4096).unwrap();
    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;

    #[test]
    fn arch_hole_constants_are_adjacent_and_below_4gib() {
        assert_eq!(PCI_MMIO32_START, MMIO32_START);
        assert_eq!(
            PCI_MMIO32_START.raw() + PCI_MMIO32_SIZE,
            PCI_ECAM_START.raw()
        );
        assert!(PCI_ECAM_START.raw() + PCI_ECAM_SIZE < KVM_IDENTITY_MAP_START.raw());
        assert_eq!(
            KVM_IDENTITY_MAP_START.raw() + KVM_IDENTITY_MAP_SIZE,
            KVM_TSS_START.raw()
        );
        assert!(KVM_TSS_START.raw() + KVM_TSS_SIZE <= RAM_64BIT_START.raw());
    }

    #[test]
    fn plan_256_mib_has_single_low_region_and_slot() {
        let size = 256 * MIB;
        let map = plan_guest_ram(size, PAGE_4K).unwrap();
        map.check_integrity().unwrap();

        let regions: Vec<_> = map.regions().collect();
        assert_eq!(regions.len(), 1);
        assert_eq!(
            regions[0].0,
            GpaRange::from_start_len(0.into(), size).unwrap()
        );
        assert_eq!(regions[0].1.id, LOW_RAM);
        assert_eq!(regions[0].1.backing, GUEST_RAM_BACKING);
        assert_eq!(regions[0].1.backing_offset, 0);

        let slots = memory::project_memslots(&map);
        assert_eq!(slots.len(), 1);
    }

    #[test]
    fn plan_exactly_3_gib_has_no_high_region() {
        let size = 3 * GIB;
        let map = plan_guest_ram(size, PAGE_4K).unwrap();
        map.check_integrity().unwrap();

        let regions: Vec<_> = map.regions().collect();
        assert_eq!(regions.len(), 1);
        assert_eq!(
            regions[0].0,
            GpaRange::from_start_len(0.into(), size).unwrap()
        );
        assert_eq!(regions[0].1.id, LOW_RAM);
        assert!(map.region(HIGH_RAM).is_none());
        assert_eq!(memory::project_memslots(&map).len(), 1);
    }

    #[test]
    fn plan_4_gib_splits_across_32bit_hole() {
        let size = 4 * GIB;
        let map = plan_guest_ram(size, PAGE_4K).unwrap();
        map.check_integrity().unwrap();

        let regions: Vec<_> = map.regions().collect();
        assert_eq!(regions.len(), 2);
        assert_eq!(
            regions[0].0,
            GpaRange::from_start_len(0.into(), 3 * GIB).unwrap()
        );
        assert_eq!(regions[0].1.id, LOW_RAM);
        assert_eq!(regions[0].1.backing_offset, 0);

        assert_eq!(
            regions[1].0,
            GpaRange::from_start_len(RAM_64BIT_START, GIB).unwrap()
        );
        assert_eq!(regions[1].1.id, HIGH_RAM);
        assert_eq!(regions[1].1.backing_offset, 3 * GIB);

        let slots = memory::project_memslots(&map);
        assert_eq!(slots.len(), 2);
    }

    #[test]
    fn plan_rejects_too_small_unaligned_and_too_large() {
        assert_eq!(
            plan_guest_ram(MIN_GUEST_RAM - PAGE_4K.get(), PAGE_4K).unwrap_err(),
            LayoutError::TooSmall {
                size: MIN_GUEST_RAM - PAGE_4K.get(),
                min: MIN_GUEST_RAM,
            }
        );

        assert_eq!(
            plan_guest_ram(MIN_GUEST_RAM + 1, PAGE_4K).unwrap_err(),
            LayoutError::Unaligned {
                size: MIN_GUEST_RAM + 1,
                page: PAGE_4K.get(),
            }
        );

        let too_large = MAX_GUEST_RAM + PAGE_4K.get();
        assert_eq!(
            too_large - MMIO32_START.raw() + RAM_64BIT_START.raw(),
            AMD_HT_HOLE_START.raw() + PAGE_4K.get()
        );
        assert_eq!(
            plan_guest_ram(too_large, PAGE_4K).unwrap_err(),
            LayoutError::TooLarge {
                size: too_large,
                max: MAX_GUEST_RAM,
            }
        );
    }

    #[test]
    fn ram_regions_never_overlap_32bit_hole_and_hole_is_reserved_in_ledger() {
        let hole =
            GpaRange::from_start_len(MMIO32_START, RAM_64BIT_START.raw() - MMIO32_START.raw())
                .unwrap();

        for size in [256 * MIB, 3 * GIB, 4 * GIB] {
            let map = plan_guest_ram(size, PAGE_4K).unwrap();
            for (range, _) in map.regions() {
                assert!(!range.overlaps(&hole));
            }

            // Every sub-range of the 32-bit hole is reserved in the GPA ledger.
            for probe in [
                MMIO32_START,
                PCI_ECAM_START,
                (PCI_ECAM_START.raw() + PCI_ECAM_SIZE).into(),
                KVM_IDENTITY_MAP_START,
                KVM_TSS_START,
                (KVM_TSS_START.raw() + KVM_TSS_SIZE).into(),
            ] {
                let probe_range = GpaRange::from_start_len(probe, PAGE_4K.get()).unwrap();
                let res = map.add_region(
                    probe_range,
                    memory::RegionRecord {
                        id: RegionId::new(99),
                        kind: memory::RegionKind::Ram,
                        backing: GUEST_RAM_BACKING,
                        backing_offset: 0,
                        access: memory::MemoryAccess::ReadWrite,
                    },
                );
                assert!(
                    res.is_err(),
                    "expected architecture reservation overlap at {probe:?}"
                );
            }
        }
    }
}
