use std::collections::BTreeSet;

use crate::geometry::{
    HostGeometry, VirtioMemConfig, VirtioMemConfigError, validate_virtio_mem_config,
};
use crate::id::RegionId;
use crate::map::{MemoryMap, RegionKind, SlotOwner};
use crate::pow2::Pow2;

/// Device-side `virtio-mem` state exposed for cross-layer restore validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtioMemRestoreView<'a> {
    pub region: RegionId,
    pub block_size: u64,
    pub plugged: &'a [bool],
}

/// Cross-layer snapshot inputs checked by [`validate_restore`] before touching OS resources.
///
/// Note: decoded PCI BAR and `virtio-iommu` mapping checks will be added here once those device
/// crates land. Internal integrity of `map` is already guaranteed by [`MemoryMap`] construction
/// and deserialization.
#[derive(Debug, Clone, Copy)]
pub struct RestoreValidationInput<'a> {
    pub map: &'a MemoryMap,
    pub host_page_size: Pow2,
    pub arch_min_block_size: Pow2,
    pub max_memslots: u32,
    pub virtio_mems: &'a [VirtioMemRestoreView<'a>],
    pub pmem_regions: &'a [RegionId],
    pub has_vfio: bool,
    pub has_balloon: bool,
    pub pending_retires: usize,
}

/// Unforgeable proof token produced only when [`validate_restore`] succeeds.
///
/// The shell must obtain this token during `Vmm::Importing` before opening files, calling `mmap`,
/// or issuing KVM memslot ioctls.
#[derive(Debug, PartialEq, Eq)]
pub struct ValidatedRestore(());

/// Errors returned by [`validate_restore`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RestoreValidationError {
    #[error("VFIO and virtio-balloon are mutually exclusive (invariant I7)")]
    VfioBalloonConflict,
    #[error(
        "snapshot contains {count} in-flight retire operation(s); Paused snapshots must have none"
    )]
    PendingRetireInSnapshot { count: usize },
    #[error("memory map has {active} active memslots, exceeding host limit {max}")]
    TooManyActiveSlots { active: usize, max: u32 },
    #[error("duplicate virtio-mem restore view for region {0:?}")]
    DuplicateVirtioMemView(RegionId),
    #[error("virtio-mem restore view references non-virtio-mem or missing region {0:?}")]
    UnexpectedVirtioMemView(RegionId),
    #[error("virtio-mem region {0:?} in MemoryMap has no matching device restore view")]
    MissingVirtioMemView(RegionId),
    #[error("virtio-mem region {region:?} failed geometry validation: {source}")]
    InvalidVirtioMemConfig {
        region: RegionId,
        #[source]
        source: VirtioMemConfigError,
    },
    #[error(
        "virtio-mem region {region:?} plugged bitmap length {actual} does not match expected block count {expected}"
    )]
    PluggedBitmapLengthMismatch {
        region: RegionId,
        expected: u64,
        actual: usize,
    },
    #[error(
        "virtio-mem region {region:?} active slots {actual:?} do not match plugged bitmap slots {expected:?}"
    )]
    VirtioMemActiveSlotMismatch {
        region: RegionId,
        expected: BTreeSet<u32>,
        actual: BTreeSet<u32>,
    },
    #[error("duplicate virtio-pmem restore entry for region {0:?}")]
    DuplicatePmemRegion(RegionId),
    #[error("virtio-pmem restore entry references non-pmem or missing region {0:?}")]
    UnexpectedPmemRegion(RegionId),
    #[error("virtio-pmem region {0:?} in MemoryMap has no matching device restore entry")]
    MissingPmemRegion(RegionId),
}

/// Validates cross-layer consistency between [`MemoryMap`] and restored device state.
pub fn validate_restore(
    input: &RestoreValidationInput<'_>,
) -> Result<ValidatedRestore, RestoreValidationError> {
    // 1. VFIO + balloon static mutual exclusion (invariant I7).
    if input.has_vfio && input.has_balloon {
        return Err(RestoreValidationError::VfioBalloonConflict);
    }

    // 2. Snapshot invariant: Paused snapshots cannot carry in-flight Retiring state.
    if input.pending_retires > 0 {
        return Err(RestoreValidationError::PendingRetireInSnapshot {
            count: input.pending_retires,
        });
    }

    // 3. Total active KVM memslot count must fit within max_memslots.
    let active_slots = input.map.slots().count();
    if active_slots > usize::try_from(input.max_memslots).unwrap_or(usize::MAX) {
        return Err(RestoreValidationError::TooManyActiveSlots {
            active: active_slots,
            max: input.max_memslots,
        });
    }

    // 4. 1-to-1 match between virtio-mem device views and RegionKind::VirtioMem regions.
    let mut map_virtio_mems = BTreeSet::new();
    let mut map_pmems = BTreeSet::new();
    for (_, record) in input.map.regions() {
        match record.kind {
            RegionKind::VirtioMem { .. } => {
                map_virtio_mems.insert(record.id);
            }
            RegionKind::Pmem => {
                map_pmems.insert(record.id);
            }
            RegionKind::Ram | RegionKind::Dimm | RegionKind::Firmware => {}
        }
    }

    let mut seen_virtio_mems = BTreeSet::new();
    for view in input.virtio_mems {
        if !seen_virtio_mems.insert(view.region) {
            return Err(RestoreValidationError::DuplicateVirtioMemView(view.region));
        }
        if !map_virtio_mems.contains(&view.region) {
            return Err(RestoreValidationError::UnexpectedVirtioMemView(view.region));
        }
    }
    if let Some(&missing) = map_virtio_mems.difference(&seen_virtio_mems).next() {
        return Err(RestoreValidationError::MissingVirtioMemView(missing));
    }

    // 5. Per-region virtio-mem geometry, bitmap length, and active-slot consistency.
    for view in input.virtio_mems {
        let (range, record) = input
            .map
            .region(view.region)
            .expect("virtio-mem region verified present in MemoryMap");
        let RegionKind::VirtioMem { slot_size } = record.kind else {
            unreachable!("region kind verified as VirtioMem");
        };
        let backing = input
            .map
            .backing(record.backing)
            .expect("MemoryMap integrity guarantees backing exists");

        let cfg = VirtioMemConfig {
            base: range.start(),
            region_size: range.len(),
            block_size: view.block_size,
            slot_size: slot_size.get(),
        };
        let host = HostGeometry {
            host_page_size: input.host_page_size,
            backing_page_size: backing.page_size,
            arch_min_block_size: input.arch_min_block_size,
            slot_budget: input.max_memslots,
        };
        let geom = validate_virtio_mem_config(&cfg, &host).map_err(|source| {
            RestoreValidationError::InvalidVirtioMemConfig {
                region: view.region,
                source,
            }
        })?;

        let actual_len = u64::try_from(view.plugged.len()).unwrap_or(u64::MAX);
        if actual_len != geom.block_count {
            return Err(RestoreValidationError::PluggedBitmapLengthMismatch {
                region: view.region,
                expected: geom.block_count,
                actual: view.plugged.len(),
            });
        }

        let mut expected_active = BTreeSet::new();
        for slot_idx in 0..geom.slot_count {
            let blocks = geom.blocks_in_slot(slot_idx);
            let start = usize::try_from(blocks.start).expect("block index fits in slice");
            let end = usize::try_from(blocks.end).expect("block index fits in slice");
            if view.plugged[start..end].iter().any(|&plugged| plugged) {
                expected_active.insert(slot_idx);
            }
        }

        let mut actual_active = BTreeSet::new();
        for (_, &owner) in input.map.slots() {
            if let SlotOwner::VirtioMemSlot { region, slot_idx } = owner
                && region == view.region
            {
                actual_active.insert(slot_idx);
            }
        }

        if actual_active != expected_active {
            return Err(RestoreValidationError::VirtioMemActiveSlotMismatch {
                region: view.region,
                expected: expected_active,
                actual: actual_active,
            });
        }
    }

    // 6. 1-to-1 match between pmem device list and RegionKind::Pmem regions.
    let mut seen_pmems = BTreeSet::new();
    for &region in input.pmem_regions {
        if !seen_pmems.insert(region) {
            return Err(RestoreValidationError::DuplicatePmemRegion(region));
        }
        if !map_pmems.contains(&region) {
            return Err(RestoreValidationError::UnexpectedPmemRegion(region));
        }
    }
    if let Some(&missing) = map_pmems.difference(&seen_pmems).next() {
        return Err(RestoreValidationError::MissingPmemRegion(missing));
    }

    Ok(ValidatedRestore(()))
}

#[cfg(test)]
mod tests {
    use core::num::NonZeroU64;
    use std::collections::BTreeSet;

    use primitive::{Gpa, GpaRange, MemslotId};

    use super::{
        RestoreValidationError, RestoreValidationInput, VirtioMemRestoreView, validate_restore,
    };
    use crate::id::{BackingId, RegionId};
    use crate::map::{BackingKind, BackingSpec, MemoryAccess, MemoryMap, RegionKind, RegionRecord};
    use crate::pow2::Pow2;

    const KIB: u64 = 1 << 10;
    const MIB: u64 = 1 << 20;

    fn page() -> Pow2 {
        Pow2::new(4 * KIB).unwrap()
    }

    fn arch_min_block() -> Pow2 {
        Pow2::new(2 * MIB).unwrap()
    }

    /// Builds a valid layout:
    /// - region 0: Ram `[0, 4 MiB)` with slot 0
    /// - region 1: VirtioMem `[8 MiB, 16 MiB)` (`slot_size = 4 MiB`, 2 slots, 4 blocks of 2 MiB),
    ///   slot 1 active (block 2 plugged), slot 0 inactive
    /// - region 2: Pmem `[16 MiB, 20 MiB)` with slot 2
    fn valid_map() -> MemoryMap {
        let slots = MemslotId::new(0)..=MemslotId::new(15);
        let map = MemoryMap::new()
            .add_backing(
                BackingId::new(0),
                BackingSpec {
                    size: 16 * MIB,
                    page_size: page(),
                    kind: BackingKind::SealedMemfd,
                },
            )
            .unwrap()
            .add_backing(
                BackingId::new(1),
                BackingSpec {
                    size: 4 * MIB,
                    page_size: page(),
                    kind: BackingKind::File,
                },
            )
            .unwrap()
            .add_region(
                GpaRange::from_start_len(Gpa::new(0), 4 * MIB).unwrap(),
                RegionRecord {
                    id: RegionId::new(0),
                    kind: RegionKind::Ram,
                    backing: BackingId::new(0),
                    backing_offset: 0,
                    access: MemoryAccess::ReadWrite,
                },
            )
            .unwrap()
            .add_region(
                GpaRange::from_start_len(Gpa::new(8 * MIB), 8 * MIB).unwrap(),
                RegionRecord {
                    id: RegionId::new(1),
                    kind: RegionKind::VirtioMem {
                        slot_size: NonZeroU64::new(4 * MIB).unwrap(),
                    },
                    backing: BackingId::new(0),
                    backing_offset: 8 * MIB,
                    access: MemoryAccess::ReadWrite,
                },
            )
            .unwrap()
            .add_region(
                GpaRange::from_start_len(Gpa::new(16 * MIB), 4 * MIB).unwrap(),
                RegionRecord {
                    id: RegionId::new(2),
                    kind: RegionKind::Pmem,
                    backing: BackingId::new(1),
                    backing_offset: 0,
                    access: MemoryAccess::ReadOnly,
                },
            )
            .unwrap();
        let (map, _) = map
            .attach_region_slot(RegionId::new(0), slots.clone())
            .unwrap();
        let (map, _) = map
            .activate_virtio_mem_slot(RegionId::new(1), 1, slots.clone())
            .unwrap();
        let (map, _) = map.attach_region_slot(RegionId::new(2), slots).unwrap();
        map
    }

    #[test]
    fn valid_restore_succeeds() {
        let map = valid_map();
        let plugged = [false, false, true, false];
        let vmem = [VirtioMemRestoreView {
            region: RegionId::new(1),
            block_size: 2 * MIB,
            plugged: &plugged,
        }];
        let pmems = [RegionId::new(2)];
        let input = RestoreValidationInput {
            map: &map,
            host_page_size: page(),
            arch_min_block_size: arch_min_block(),
            max_memslots: 32,
            virtio_mems: &vmem,
            pmem_regions: &pmems,
            has_vfio: true,
            has_balloon: false,
            pending_retires: 0,
        };
        assert!(validate_restore(&input).is_ok());
    }

    #[test]
    fn rejects_every_cross_layer_violation() {
        let map = valid_map();
        let plugged = [false, false, true, false];
        let vmem = [VirtioMemRestoreView {
            region: RegionId::new(1),
            block_size: 2 * MIB,
            plugged: &plugged,
        }];
        let pmems = [RegionId::new(2)];
        let base_input = RestoreValidationInput {
            map: &map,
            host_page_size: page(),
            arch_min_block_size: arch_min_block(),
            max_memslots: 32,
            virtio_mems: &vmem,
            pmem_regions: &pmems,
            has_vfio: false,
            has_balloon: false,
            pending_retires: 0,
        };

        // 1. VfioBalloonConflict
        assert_eq!(
            validate_restore(&RestoreValidationInput {
                has_vfio: true,
                has_balloon: true,
                ..base_input
            }),
            Err(RestoreValidationError::VfioBalloonConflict)
        );

        // 2. PendingRetireInSnapshot
        assert_eq!(
            validate_restore(&RestoreValidationInput {
                pending_retires: 1,
                ..base_input
            }),
            Err(RestoreValidationError::PendingRetireInSnapshot { count: 1 })
        );

        // 3. TooManyActiveSlots (map has 3 active slots)
        assert_eq!(
            validate_restore(&RestoreValidationInput {
                max_memslots: 2,
                ..base_input
            }),
            Err(RestoreValidationError::TooManyActiveSlots { active: 3, max: 2 })
        );

        // 4a. DuplicateVirtioMemView
        let dup_vmem = [vmem[0], vmem[0]];
        assert_eq!(
            validate_restore(&RestoreValidationInput {
                virtio_mems: &dup_vmem,
                ..base_input
            }),
            Err(RestoreValidationError::DuplicateVirtioMemView(
                RegionId::new(1)
            ))
        );

        // 4b. UnexpectedVirtioMemView (points to Ram region 0)
        let bad_vmem = [
            vmem[0],
            VirtioMemRestoreView {
                region: RegionId::new(0),
                block_size: 2 * MIB,
                plugged: &plugged,
            },
        ];
        assert_eq!(
            validate_restore(&RestoreValidationInput {
                virtio_mems: &bad_vmem,
                ..base_input
            }),
            Err(RestoreValidationError::UnexpectedVirtioMemView(
                RegionId::new(0)
            ))
        );

        // 4c. MissingVirtioMemView
        assert_eq!(
            validate_restore(&RestoreValidationInput {
                virtio_mems: &[],
                ..base_input
            }),
            Err(RestoreValidationError::MissingVirtioMemView(RegionId::new(
                1
            )))
        );

        // 5a. InvalidVirtioMemConfig (non-power-of-two block_size)
        let bad_cfg_vmem = [VirtioMemRestoreView {
            region: RegionId::new(1),
            block_size: 3 * MIB,
            plugged: &plugged,
        }];
        assert!(matches!(
            validate_restore(&RestoreValidationInput {
                virtio_mems: &bad_cfg_vmem,
                ..base_input
            }),
            Err(RestoreValidationError::InvalidVirtioMemConfig {
                region,
                ..
            }) if region == RegionId::new(1)
        ));

        // 5b. PluggedBitmapLengthMismatch
        let short_plugged = [false, true];
        let short_vmem = [VirtioMemRestoreView {
            region: RegionId::new(1),
            block_size: 2 * MIB,
            plugged: &short_plugged,
        }];
        assert_eq!(
            validate_restore(&RestoreValidationInput {
                virtio_mems: &short_vmem,
                ..base_input
            }),
            Err(RestoreValidationError::PluggedBitmapLengthMismatch {
                region: RegionId::new(1),
                expected: 4,
                actual: 2,
            })
        );

        // 5c. VirtioMemActiveSlotMismatch (bitmap says slot 0 active, map has slot 1 active)
        let mismatched_plugged = [true, false, false, false];
        let mismatched_vmem = [VirtioMemRestoreView {
            region: RegionId::new(1),
            block_size: 2 * MIB,
            plugged: &mismatched_plugged,
        }];
        assert_eq!(
            validate_restore(&RestoreValidationInput {
                virtio_mems: &mismatched_vmem,
                ..base_input
            }),
            Err(RestoreValidationError::VirtioMemActiveSlotMismatch {
                region: RegionId::new(1),
                expected: BTreeSet::from([0]),
                actual: BTreeSet::from([1]),
            })
        );

        // 6a. DuplicatePmemRegion
        let dup_pmem = [RegionId::new(2), RegionId::new(2)];
        assert_eq!(
            validate_restore(&RestoreValidationInput {
                pmem_regions: &dup_pmem,
                ..base_input
            }),
            Err(RestoreValidationError::DuplicatePmemRegion(RegionId::new(
                2
            )))
        );

        // 6b. UnexpectedPmemRegion
        let bad_pmem = [RegionId::new(2), RegionId::new(0)];
        assert_eq!(
            validate_restore(&RestoreValidationInput {
                pmem_regions: &bad_pmem,
                ..base_input
            }),
            Err(RestoreValidationError::UnexpectedPmemRegion(RegionId::new(
                0
            )))
        );

        // 6c. MissingPmemRegion
        assert_eq!(
            validate_restore(&RestoreValidationInput {
                pmem_regions: &[],
                ..base_input
            }),
            Err(RestoreValidationError::MissingPmemRegion(RegionId::new(2)))
        );
    }
}
