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
