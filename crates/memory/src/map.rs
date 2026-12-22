use core::num::NonZeroU64;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::RangeInclusive;

use primitive::{
    BackingId, Gpa, GpaRange, IdLedger, IdLedgerError, MemslotId, Pow2, RangeLedger,
    RangeLedgerError, RegionId,
};
use serde::{Deserialize, Serialize};

use crate::geometry;

/// Host memory backing kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BackingKind {
    /// Sealed `memfd` (`F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL`) mapped `MAP_SHARED`.
    SealedMemfd,
    /// File-backed mapping (e.g., `virtio-pmem`).
    File,
}

/// Pure metadata describing a host backing object (fd and `mmap` live in the shell).
///
/// The backing ID is the key in [`MemoryMap`]'s backing map and is not duplicated here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackingSpec {
    pub size: u64,
    pub page_size: Pow2,
    pub kind: BackingKind,
}

/// Guest physical memory access permissions for a region.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MemoryAccess {
    ReadWrite,
    ReadOnly,
}

/// Host-placed memory region classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RegionKind {
    Ram,
    Dimm,
    /// Dynamic `virtio-mem` region.
    ///
    /// Slot partitioning (`slot_size`) belongs to the memory map because it governs KVM memslot
    /// projection; `block_size` and the plugged-block bitmap belong solely to `virtio-mem` device
    /// state.
    VirtioMem {
        slot_size: NonZeroU64,
    },
    Pmem,
    Firmware,
}

/// Pure placement record for a host-placed memory region.
///
/// Does not repeat [`GpaRange`]; the range is stored exclusively as the key in `gpa_ledger`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegionRecord {
    pub id: RegionId,
    pub kind: RegionKind,
    pub backing: BackingId,
    pub backing_offset: u64,
    pub access: MemoryAccess,
}

/// Fixed architecture-reserved GPA intervals recorded in `gpa_ledger`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ArchReserveKind {
    BootLow,
    /// Below 4 GiB, where PCI functions get their memory windows.
    PciMmio32,
    /// Configuration space of the PCI functions.
    PciEcam,
    /// The rest of the hole that devices and KVM leave below 4 GiB.
    Mmio32Hole,
    KvmTss,
    KvmIdentityMap,
    AmdHtHole,
    AddressSpaceTop,
}

/// Entry stored in [`MemoryMap`]'s `gpa_ledger`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GpaEntry {
    ArchReserved(ArchReserveKind),
    Region(RegionRecord),
}

/// Owner of an active KVM memslot ID in `slot_ledger`.
///
/// Note: `DecodedBar` will be added here once the `pci` crate lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum SlotOwner {
    Region(RegionId),
    VirtioMemSlot { region: RegionId, slot_idx: u32 },
}

/// Errors returned by [`MemoryMap`] operations and integrity validation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MapError {
    #[error("backing {0:?} already exists")]
    DuplicateBacking(BackingId),
    #[error("backing {backing:?} size {size} is not aligned to page size {page_size}")]
    UnalignedBackingSize {
        backing: BackingId,
        size: u64,
        page_size: u64,
    },
    #[error("region {0:?} already exists")]
    DuplicateRegion(RegionId),
    #[error("region {0:?} does not exist")]
    RegionNotFound(RegionId),
    #[error("region {region:?} references missing backing {backing:?}")]
    MissingBacking {
        region: RegionId,
        backing: BackingId,
    },
    #[error(
        "region {region:?} slice [{offset}, +{len}) exceeds backing {backing:?} size {backing_size}"
    )]
    BackingOutOfBounds {
        region: RegionId,
        backing: BackingId,
        offset: u64,
        len: u64,
        backing_size: u64,
    },
    #[error(
        "region {region:?} range {range:?} or backing offset {backing_offset} is not aligned to backing page size {page_size}"
    )]
    UnalignedRegion {
        region: RegionId,
        range: GpaRange,
        backing_offset: u64,
        page_size: u64,
    },
    #[error(
        "virtio-mem region {region:?} slot size {slot_size} is not aligned to backing page size {page_size}"
    )]
    UnalignedSlotSize {
        region: RegionId,
        slot_size: u64,
        page_size: u64,
    },
    #[error(
        "virtio-mem region {region:?} range {range:?} with slot size {slot_size} exceeds u32 slot count"
    )]
    SlotCountOverflow {
        region: RegionId,
        range: GpaRange,
        slot_size: u64,
    },
    #[error("region {0:?} still has active memslot bindings")]
    RegionHasActiveSlots(RegionId),
    #[error("slot owner {owner:?} does not match kind of region {region:?}")]
    SlotKindMismatch { region: RegionId, owner: SlotOwner },
    #[error(
        "virtio-mem slot index {slot_idx} out of range for region {region:?} (slot count {slot_count})"
    )]
    SlotIndexOutOfRange {
        region: RegionId,
        slot_idx: u32,
        slot_count: u32,
    },
    #[error("slot owner {0:?} already has an active memslot")]
    SlotAlreadyAttached(SlotOwner),
    #[error("GPA ledger error: {0}")]
    GpaLedger(#[from] RangeLedgerError<Gpa>),
    #[error("slot ID ledger error: {0}")]
    SlotLedger(#[from] IdLedgerError<MemslotId>),
}

/// Zero-redundancy immutable source of truth for host-placed guest memory and active slot IDs.
///
/// Deserialization replays both ledgers and executes [`Self::check_integrity`] before constructing
/// a value, so corrupted snapshots cannot enter memory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawMemoryMap", into = "RawMemoryMap")]
pub struct MemoryMap {
    backings: BTreeMap<BackingId, BackingSpec>,
    gpa_ledger: RangeLedger<Gpa, GpaEntry>,
    slot_ledger: IdLedger<MemslotId, SlotOwner>,
}

#[derive(Serialize, Deserialize)]
struct RawMemoryMap {
    backings: Vec<(BackingId, BackingSpec)>,
    gpa_ledger: RangeLedger<Gpa, GpaEntry>,
    slot_ledger: IdLedger<MemslotId, SlotOwner>,
}

impl TryFrom<RawMemoryMap> for MemoryMap {
    type Error = MapError;

    fn try_from(raw: RawMemoryMap) -> Result<Self, Self::Error> {
        let mut backings = BTreeMap::new();
        for (id, spec) in raw.backings {
            if backings.insert(id, spec).is_some() {
                return Err(MapError::DuplicateBacking(id));
            }
        }
        let map = Self {
            backings,
            gpa_ledger: raw.gpa_ledger,
            slot_ledger: raw.slot_ledger,
        };
        map.check_integrity()?;
        Ok(map)
    }
}

impl From<MemoryMap> for RawMemoryMap {
    fn from(map: MemoryMap) -> Self {
        Self {
            backings: map.backings.into_iter().collect(),
            gpa_ledger: map.gpa_ledger,
            slot_ledger: map.slot_ledger,
        }
    }
}

impl Default for MemoryMap {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryMap {
    /// Creates an empty memory map.
    pub fn new() -> Self {
        Self {
            backings: BTreeMap::new(),
            gpa_ledger: RangeLedger::new(),
            slot_ledger: IdLedger::new(),
        }
    }

    /// Reserves a fixed architecture GPA range so dynamic placements cannot overlap it.
    pub fn reserve_arch(&self, range: GpaRange, kind: ArchReserveKind) -> Result<Self, MapError> {
        let gpa_ledger = self
            .gpa_ledger
            .reserve_exact(range, GpaEntry::ArchReserved(kind))?;
        Ok(Self {
            backings: self.backings.clone(),
            gpa_ledger,
            slot_ledger: self.slot_ledger.clone(),
        })
    }

    /// Registers a backing object's metadata.
    pub fn add_backing(&self, id: BackingId, spec: BackingSpec) -> Result<Self, MapError> {
        if self.backings.contains_key(&id) {
            return Err(MapError::DuplicateBacking(id));
        }
        if !spec.page_size.is_aligned(spec.size) {
            return Err(MapError::UnalignedBackingSize {
                backing: id,
                size: spec.size,
                page_size: spec.page_size.get(),
            });
        }
        let mut backings = self.backings.clone();
        backings.insert(id, spec);
        Ok(Self {
            backings,
            gpa_ledger: self.gpa_ledger.clone(),
            slot_ledger: self.slot_ledger.clone(),
        })
    }

    /// Places a host-managed memory region at `range` without attaching a KVM memslot yet.
    pub fn add_region(&self, range: GpaRange, record: RegionRecord) -> Result<Self, MapError> {
        if self.region(record.id).is_some() {
            return Err(MapError::DuplicateRegion(record.id));
        }
        self.validate_region_against_backing(range, &record)?;
        let gpa_ledger = self
            .gpa_ledger
            .reserve_exact(range, GpaEntry::Region(record))?;
        Ok(Self {
            backings: self.backings.clone(),
            gpa_ledger,
            slot_ledger: self.slot_ledger.clone(),
        })
    }

    /// Removes a host-placed memory region once all of its memslot bindings have been released.
    pub fn remove_region(&self, id: RegionId) -> Result<(Self, GpaRange, RegionRecord), MapError> {
        let (range, _) = self.region(id).ok_or(MapError::RegionNotFound(id))?;
        if self.has_any_slot_for_region(id) {
            return Err(MapError::RegionHasActiveSlots(id));
        }
        let (gpa_ledger, entry) = self.gpa_ledger.release(range)?;
        let GpaEntry::Region(record) = entry else {
            unreachable!("range was looked up as a Region entry");
        };
        let next = Self {
            backings: self.backings.clone(),
            gpa_ledger,
            slot_ledger: self.slot_ledger.clone(),
        };
        Ok((next, range, record))
    }

    /// Allocates and binds a memslot ID for a whole-region placement (anything except `VirtioMem`).
    pub fn attach_region_slot(
        &self,
        id: RegionId,
        candidates: RangeInclusive<MemslotId>,
    ) -> Result<(Self, MemslotId), MapError> {
        let (_, record) = self.region(id).ok_or(MapError::RegionNotFound(id))?;
        let owner = SlotOwner::Region(id);
        if matches!(record.kind, RegionKind::VirtioMem { .. }) {
            return Err(MapError::SlotKindMismatch { region: id, owner });
        }
        if self.slot_of(&owner).is_some() {
            return Err(MapError::SlotAlreadyAttached(owner));
        }
        let (slot_ledger, slot_id) = self.slot_ledger.allocate(candidates, owner)?;
        let next = Self {
            backings: self.backings.clone(),
            gpa_ledger: self.gpa_ledger.clone(),
            slot_ledger,
        };
        Ok((next, slot_id))
    }

    /// Allocates and binds a memslot ID for dynamic slot `slot_idx` of a `VirtioMem` region.
    pub fn activate_virtio_mem_slot(
        &self,
        id: RegionId,
        slot_idx: u32,
        candidates: RangeInclusive<MemslotId>,
    ) -> Result<(Self, MemslotId), MapError> {
        let (range, record) = self.region(id).ok_or(MapError::RegionNotFound(id))?;
        let owner = SlotOwner::VirtioMemSlot {
            region: id,
            slot_idx,
        };
        let RegionKind::VirtioMem { slot_size } = record.kind else {
            return Err(MapError::SlotKindMismatch { region: id, owner });
        };
        let count = geometry::slot_count(range, slot_size).ok_or(MapError::SlotCountOverflow {
            region: id,
            range,
            slot_size: slot_size.get(),
        })?;
        if slot_idx >= count {
            return Err(MapError::SlotIndexOutOfRange {
                region: id,
                slot_idx,
                slot_count: count,
            });
        }
        if self.slot_of(&owner).is_some() {
            return Err(MapError::SlotAlreadyAttached(owner));
        }
        let (slot_ledger, slot_id) = self.slot_ledger.allocate(candidates, owner)?;
        let next = Self {
            backings: self.backings.clone(),
            gpa_ledger: self.gpa_ledger.clone(),
            slot_ledger,
        };
        Ok((next, slot_id))
    }

    /// Releases an active memslot ID binding.
    pub fn release_slot(&self, slot: MemslotId) -> Result<(Self, SlotOwner), MapError> {
        let (slot_ledger, owner) = self.slot_ledger.release(slot)?;
        let next = Self {
            backings: self.backings.clone(),
            gpa_ledger: self.gpa_ledger.clone(),
            slot_ledger,
        };
        Ok((next, owner))
    }

    /// Looks up a region by ID via linear scan over `gpa_ledger`.
    pub fn region(&self, id: RegionId) -> Option<(GpaRange, &RegionRecord)> {
        self.regions().find(|(_, rec)| rec.id == id)
    }

    /// Iterates over all host-placed regions in ascending GPA order.
    pub fn regions(&self) -> impl Iterator<Item = (GpaRange, &RegionRecord)> {
        self.gpa_ledger.records().filter_map(|(range, entry)| {
            if let GpaEntry::Region(record) = entry {
                Some((range, record))
            } else {
                None
            }
        })
    }

    /// Looks up a backing's metadata by ID.
    pub fn backing(&self, id: BackingId) -> Option<&BackingSpec> {
        self.backings.get(&id)
    }

    /// Iterates over all active `(MemslotId, &SlotOwner)` bindings in ascending slot ID order.
    pub fn slots(&self) -> impl Iterator<Item = (MemslotId, &SlotOwner)> {
        self.slot_ledger.records()
    }

    /// Returns the memslot ID currently bound to `owner`, if any.
    pub fn slot_of(&self, owner: &SlotOwner) -> Option<MemslotId> {
        self.slot_ledger
            .records()
            .find_map(|(id, existing)| (existing == owner).then_some(id))
    }

    /// Checks every cross-field integrity invariant of [`MemoryMap`].
    pub fn check_integrity(&self) -> Result<(), MapError> {
        for (&id, spec) in &self.backings {
            if !spec.page_size.is_aligned(spec.size) {
                return Err(MapError::UnalignedBackingSize {
                    backing: id,
                    size: spec.size,
                    page_size: spec.page_size.get(),
                });
            }
        }

        let mut regions_by_id = BTreeMap::new();
        for (range, record) in self.regions() {
            if regions_by_id.insert(record.id, (range, record)).is_some() {
                return Err(MapError::DuplicateRegion(record.id));
            }
            self.validate_region_against_backing(range, record)?;
        }

        let mut seen_owners = BTreeSet::new();
        for (_, &owner) in self.slots() {
            if !seen_owners.insert(owner) {
                return Err(MapError::SlotAlreadyAttached(owner));
            }
            match owner {
                SlotOwner::Region(id) => {
                    let Some((_, record)) = regions_by_id.get(&id) else {
                        return Err(MapError::RegionNotFound(id));
                    };
                    if matches!(record.kind, RegionKind::VirtioMem { .. }) {
                        return Err(MapError::SlotKindMismatch { region: id, owner });
                    }
                }
                SlotOwner::VirtioMemSlot { region, slot_idx } => {
                    let Some(&(range, record)) = regions_by_id.get(&region) else {
                        return Err(MapError::RegionNotFound(region));
                    };
                    let RegionKind::VirtioMem { slot_size } = record.kind else {
                        return Err(MapError::SlotKindMismatch { region, owner });
                    };
                    let count = geometry::slot_count(range, slot_size).ok_or(
                        MapError::SlotCountOverflow {
                            region,
                            range,
                            slot_size: slot_size.get(),
                        },
                    )?;
                    if slot_idx >= count {
                        return Err(MapError::SlotIndexOutOfRange {
                            region,
                            slot_idx,
                            slot_count: count,
                        });
                    }
                }
            }
        }

        Ok(())
    }

    fn has_any_slot_for_region(&self, id: RegionId) -> bool {
        self.slot_ledger.records().any(|(_, owner)| match owner {
            SlotOwner::Region(r) => *r == id,
            SlotOwner::VirtioMemSlot { region, .. } => *region == id,
        })
    }

    fn validate_region_against_backing(
        &self,
        range: GpaRange,
        record: &RegionRecord,
    ) -> Result<(), MapError> {
        let backing = self
            .backings
            .get(&record.backing)
            .ok_or(MapError::MissingBacking {
                region: record.id,
                backing: record.backing,
            })?;

        let end = record
            .backing_offset
            .checked_add(range.len())
            .filter(|&end| end <= backing.size)
            .ok_or(MapError::BackingOutOfBounds {
                region: record.id,
                backing: record.backing,
                offset: record.backing_offset,
                len: range.len(),
                backing_size: backing.size,
            })?;
        let _ = end;

        if !backing.page_size.is_aligned(range.start().raw())
            || !backing.page_size.is_aligned(range.len())
            || !backing.page_size.is_aligned(record.backing_offset)
        {
            return Err(MapError::UnalignedRegion {
                region: record.id,
                range,
                backing_offset: record.backing_offset,
                page_size: backing.page_size.get(),
            });
        }

        if let RegionKind::VirtioMem { slot_size } = record.kind {
            if !backing.page_size.is_aligned(slot_size.get()) {
                return Err(MapError::UnalignedSlotSize {
                    region: record.id,
                    slot_size: slot_size.get(),
                    page_size: backing.page_size.get(),
                });
            }
            if geometry::slot_count(range, slot_size).is_none() {
                return Err(MapError::SlotCountOverflow {
                    region: record.id,
                    range,
                    slot_size: slot_size.get(),
                });
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use core::num::NonZeroU64;

    use primitive::{
        BackingId, Gpa, GpaRange, IdLedgerError, MemslotId, Pow2, RangeLedgerError, RegionId,
    };
    use proptest::strategy::Strategy;
    use proptest::{collection, prop_assert, prop_assert_eq, prop_oneof, proptest};

    use super::{
        ArchReserveKind, BackingKind, BackingSpec, GpaEntry, MapError, MemoryAccess, MemoryMap,
        RegionKind, RegionRecord, SlotOwner,
    };

    const PAGE: u64 = 4096;
    const MIB: u64 = 1 << 20;

    fn page() -> Pow2 {
        Pow2::new(PAGE).unwrap()
    }

    fn base_map() -> MemoryMap {
        MemoryMap::new()
            .add_backing(
                BackingId::new(0),
                BackingSpec {
                    size: 16 * MIB,
                    page_size: page(),
                    kind: BackingKind::SealedMemfd,
                },
            )
            .unwrap()
    }

    fn ram_record(id: u32, backing: u32, offset: u64) -> RegionRecord {
        RegionRecord {
            id: RegionId::new(id),
            kind: RegionKind::Ram,
            backing: BackingId::new(backing),
            backing_offset: offset,
            access: MemoryAccess::ReadWrite,
        }
    }

    fn vmem_record(id: u32, backing: u32, offset: u64, slot_size: u64) -> RegionRecord {
        RegionRecord {
            id: RegionId::new(id),
            kind: RegionKind::VirtioMem {
                slot_size: NonZeroU64::new(slot_size).unwrap(),
            },
            backing: BackingId::new(backing),
            backing_offset: offset,
            access: MemoryAccess::ReadWrite,
        }
    }

    #[test]
    fn covers_every_map_error_branch() {
        let map = base_map();
        let slots = MemslotId::new(0)..=MemslotId::new(15);

        // DuplicateBacking & UnalignedBackingSize
        assert_eq!(
            map.add_backing(
                BackingId::new(0),
                BackingSpec {
                    size: PAGE,
                    page_size: page(),
                    kind: BackingKind::SealedMemfd,
                },
            ),
            Err(MapError::DuplicateBacking(BackingId::new(0)))
        );
        assert_eq!(
            map.add_backing(
                BackingId::new(1),
                BackingSpec {
                    size: PAGE + 1,
                    page_size: page(),
                    kind: BackingKind::File,
                },
            ),
            Err(MapError::UnalignedBackingSize {
                backing: BackingId::new(1),
                size: PAGE + 1,
                page_size: PAGE,
            })
        );

        // MissingBacking
        let r0 = GpaRange::from_start_len(0.into(), MIB).unwrap();
        assert_eq!(
            map.add_region(r0, ram_record(0, 99, 0)),
            Err(MapError::MissingBacking {
                region: RegionId::new(0),
                backing: BackingId::new(99),
            })
        );

        // BackingOutOfBounds
        assert_eq!(
            map.add_region(r0, ram_record(0, 0, 16 * MIB)),
            Err(MapError::BackingOutOfBounds {
                region: RegionId::new(0),
                backing: BackingId::new(0),
                offset: 16 * MIB,
                len: MIB,
                backing_size: 16 * MIB,
            })
        );

        // UnalignedRegion (start, len, offset)
        let unaligned_start = GpaRange::from_start_len(1.into(), PAGE).unwrap();
        assert!(matches!(
            map.add_region(unaligned_start, ram_record(0, 0, 0)),
            Err(MapError::UnalignedRegion { .. })
        ));
        let unaligned_len = GpaRange::from_start_len(0.into(), PAGE + 1).unwrap();
        assert!(matches!(
            map.add_region(unaligned_len, ram_record(0, 0, 0)),
            Err(MapError::UnalignedRegion { .. })
        ));
        assert!(matches!(
            map.add_region(r0, ram_record(0, 0, 1)),
            Err(MapError::UnalignedRegion { .. })
        ));

        // UnalignedSlotSize
        assert!(matches!(
            map.add_region(r0, vmem_record(0, 0, 0, PAGE + 1)),
            Err(MapError::UnalignedSlotSize { .. })
        ));

        // SlotCountOverflow (metadata-only with page_size = 1)
        let huge_len = u64::from(u32::MAX) + 1;
        let map_tiny_page = MemoryMap::new()
            .add_backing(
                BackingId::new(0),
                BackingSpec {
                    size: huge_len,
                    page_size: Pow2::new(1).unwrap(),
                    kind: BackingKind::SealedMemfd,
                },
            )
            .unwrap();
        let huge_range = GpaRange::from_start_len(0.into(), huge_len).unwrap();
        assert!(matches!(
            map_tiny_page.add_region(huge_range, vmem_record(0, 0, 0, 1)),
            Err(MapError::SlotCountOverflow { .. })
        ));

        // DuplicateRegion & GpaLedger overlap
        let map = map
            .reserve_arch(
                GpaRange::from_start_len(0x000a_0000.into(), 6 * PAGE).unwrap(),
                ArchReserveKind::BootLow,
            )
            .unwrap();
        assert!(matches!(
            map.add_region(r0, ram_record(0, 0, 0)),
            Err(MapError::GpaLedger(RangeLedgerError::Overlap { .. }))
        ));

        let r1 = GpaRange::from_start_len(MIB.into(), MIB).unwrap();
        let map = map.add_region(r1, ram_record(1, 0, 0)).unwrap();
        let r2 = GpaRange::from_start_len((2 * MIB).into(), MIB).unwrap();
        assert_eq!(
            map.add_region(r2, ram_record(1, 0, MIB)),
            Err(MapError::DuplicateRegion(RegionId::new(1)))
        );

        // RegionNotFound
        assert_eq!(
            map.remove_region(RegionId::new(42)),
            Err(MapError::RegionNotFound(RegionId::new(42)))
        );
        assert_eq!(
            map.attach_region_slot(RegionId::new(42), slots.clone()),
            Err(MapError::RegionNotFound(RegionId::new(42)))
        );
        assert_eq!(
            map.activate_virtio_mem_slot(RegionId::new(42), 0, slots.clone()),
            Err(MapError::RegionNotFound(RegionId::new(42)))
        );

        // SlotKindMismatch & SlotAlreadyAttached & RegionHasActiveSlots & SlotLedger errors
        assert!(matches!(
            map.activate_virtio_mem_slot(RegionId::new(1), 0, slots.clone()),
            Err(MapError::SlotKindMismatch { .. })
        ));
        let (map, s0) = map
            .attach_region_slot(RegionId::new(1), slots.clone())
            .unwrap();
        assert_eq!(
            map.attach_region_slot(RegionId::new(1), slots.clone()),
            Err(MapError::SlotAlreadyAttached(SlotOwner::Region(
                RegionId::new(1)
            )))
        );
        assert_eq!(
            map.remove_region(RegionId::new(1)),
            Err(MapError::RegionHasActiveSlots(RegionId::new(1)))
        );
        assert_eq!(
            map.release_slot(MemslotId::new(99)),
            Err(MapError::SlotLedger(IdLedgerError::NotFound(
                MemslotId::new(99)
            )))
        );

        // VirtioMem slot errors: SlotKindMismatch, SlotIndexOutOfRange, SlotAlreadyAttached, Exhausted
        let vmem_range = GpaRange::from_start_len((4 * MIB).into(), 3 * MIB).unwrap();
        let map = map
            .add_region(vmem_range, vmem_record(2, 0, 2 * MIB, 2 * MIB))
            .unwrap();
        assert!(matches!(
            map.attach_region_slot(RegionId::new(2), slots.clone()),
            Err(MapError::SlotKindMismatch { .. })
        ));
        assert_eq!(
            map.activate_virtio_mem_slot(RegionId::new(2), 2, slots.clone()),
            Err(MapError::SlotIndexOutOfRange {
                region: RegionId::new(2),
                slot_idx: 2,
                slot_count: 2,
            })
        );
        assert_eq!(
            map.activate_virtio_mem_slot(RegionId::new(2), 0, s0..=s0),
            Err(MapError::SlotLedger(IdLedgerError::Exhausted))
        );
        let (map, s1) = map
            .activate_virtio_mem_slot(RegionId::new(2), 1, slots.clone())
            .unwrap();
        assert_eq!(
            map.activate_virtio_mem_slot(RegionId::new(2), 1, slots),
            Err(MapError::SlotAlreadyAttached(SlotOwner::VirtioMemSlot {
                region: RegionId::new(2),
                slot_idx: 1,
            }))
        );

        // Clean release + remove
        let (map, _) = map.release_slot(s1).unwrap();
        let (map, removed_range, _) = map.remove_region(RegionId::new(2)).unwrap();
        assert_eq!(removed_range, vmem_range);
        let (map, _) = map.release_slot(s0).unwrap();
        let (map, _, _) = map.remove_region(RegionId::new(1)).unwrap();
        assert_eq!(map.regions().count(), 0);
        assert_eq!(map.slots().count(), 0);
    }

    #[test]
    fn serde_rejects_corrupted_snapshots() {
        let valid = base_map()
            .add_region(
                GpaRange::from_start_len(0.into(), 2 * MIB).unwrap(),
                vmem_record(1, 0, 0, MIB),
            )
            .unwrap();
        let (valid, _) = valid
            .activate_virtio_mem_slot(RegionId::new(1), 0, MemslotId::new(0)..=MemslotId::new(7))
            .unwrap();

        let json = serde_json::to_string(&valid).unwrap();
        let roundtrip: MemoryMap = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip, valid);

        // 1. Overlapping ranges in gpa_ledger
        let overlapping = format!(
            r#"{{
                "backings": [[0, {{"size": {size}, "page_size": {PAGE}, "kind": "SealedMemfd"}}]],
                "gpa_ledger": [
                    [{{"start": 0, "last": {l1}}}, {{"Region": {{"id": 1, "kind": "Ram", "backing": 0, "backing_offset": 0, "access": "ReadWrite"}}}}],
                    [{{"start": {PAGE}, "last": {l2}}}, {{"Region": {{"id": 2, "kind": "Ram", "backing": 0, "backing_offset": 0, "access": "ReadWrite"}}}}]
                ],
                "slot_ledger": []
            }}"#,
            size = 4 * PAGE,
            l1 = 2 * PAGE - 1,
            l2 = 3 * PAGE - 1,
        );
        assert!(serde_json::from_str::<MemoryMap>(&overlapping).is_err());

        // 2. Dangling backing reference
        let dangling_backing = format!(
            r#"{{
                "backings": [],
                "gpa_ledger": [
                    [{{"start": 0, "last": {last}}}, {{"Region": {{"id": 1, "kind": "Ram", "backing": 7, "backing_offset": 0, "access": "ReadWrite"}}}}]
                ],
                "slot_ledger": []
            }}"#,
            last = PAGE - 1,
        );
        assert!(serde_json::from_str::<MemoryMap>(&dangling_backing).is_err());

        // 3. Mismatched SlotOwner (Region slot pointing to VirtioMem)
        let mismatched_slot = format!(
            r#"{{
                "backings": [[0, {{"size": {size}, "page_size": {PAGE}, "kind": "SealedMemfd"}}]],
                "gpa_ledger": [
                    [{{"start": 0, "last": {last}}}, {{"Region": {{"id": 1, "kind": {{"VirtioMem": {{"slot_size": {PAGE}}}}}, "backing": 0, "backing_offset": 0, "access": "ReadWrite"}}}}]
                ],
                "slot_ledger": [[0, {{"Region": 1}}]]
            }}"#,
            size = 2 * PAGE,
            last = 2 * PAGE - 1,
        );
        assert!(serde_json::from_str::<MemoryMap>(&mismatched_slot).is_err());

        // 4. Duplicate BackingId
        let dup_backing = format!(
            r#"{{
                "backings": [
                    [0, {{"size": {PAGE}, "page_size": {PAGE}, "kind": "SealedMemfd"}}],
                    [0, {{"size": {PAGE}, "page_size": {PAGE}, "kind": "File"}}]
                ],
                "gpa_ledger": [],
                "slot_ledger": []
            }}"#,
        );
        assert!(serde_json::from_str::<MemoryMap>(&dup_backing).is_err());

        // 5. Duplicate SlotOwner (two slot IDs bound to same region)
        let dup_owner = format!(
            r#"{{
                "backings": [[0, {{"size": {PAGE}, "page_size": {PAGE}, "kind": "SealedMemfd"}}]],
                "gpa_ledger": [
                    [{{"start": 0, "last": {last}}}, {{"Region": {{"id": 1, "kind": "Ram", "backing": 0, "backing_offset": 0, "access": "ReadWrite"}}}}]
                ],
                "slot_ledger": [[0, {{"Region": 1}}], [1, {{"Region": 1}}]]
            }}"#,
            last = PAGE - 1,
        );
        assert!(serde_json::from_str::<MemoryMap>(&dup_owner).is_err());
    }

    #[derive(Debug, Clone)]
    enum MapOp {
        AddBacking {
            id: u32,
            pages: u64,
        },
        ReserveArch {
            start_page: u64,
            pages: u64,
        },
        AddRegion {
            id: u32,
            start_page: u64,
            pages: u64,
            backing: u32,
            offset_page: u64,
            is_vmem: bool,
            slot_pages: u64,
        },
        RemoveRegion {
            id: u32,
        },
        AttachRegionSlot {
            id: u32,
        },
        ActivateVmemSlot {
            id: u32,
            slot_idx: u32,
        },
        ReleaseSlot {
            idx: usize,
        },
    }

    fn map_op_strategy() -> impl Strategy<Value = MapOp> {
        prop_oneof![
            (0u32..4, 1u64..=32).prop_map(|(id, pages)| MapOp::AddBacking { id, pages }),
            (0u64..48, 1u64..=4)
                .prop_map(|(start_page, pages)| MapOp::ReserveArch { start_page, pages }),
            (
                0u32..10,
                0u64..48,
                1u64..=8,
                0u32..4,
                0u64..16,
                proptest::bool::ANY,
                1u64..=4,
            )
                .prop_map(
                    |(id, start_page, pages, backing, offset_page, is_vmem, slot_pages)| {
                        MapOp::AddRegion {
                            id,
                            start_page,
                            pages,
                            backing,
                            offset_page,
                            is_vmem,
                            slot_pages,
                        }
                    },
                ),
            (0u32..10).prop_map(|id| MapOp::RemoveRegion { id }),
            (0u32..10).prop_map(|id| MapOp::AttachRegionSlot { id }),
            (0u32..10, 0u32..6).prop_map(|(id, slot_idx)| MapOp::ActivateVmemSlot { id, slot_idx }),
            (0usize..16).prop_map(|idx| MapOp::ReleaseSlot { idx }),
        ]
    }

    proptest! {
        #[test]
        fn memory_map_invariants(ops in collection::vec(map_op_strategy(), 0..64)) {
            let candidates = MemslotId::new(0)..=MemslotId::new(31);
            let mut map = MemoryMap::new();

            for op in ops {
                let next = match op {
                    MapOp::AddBacking { id, pages } => map.add_backing(
                        BackingId::new(id),
                        BackingSpec {
                            size: pages * PAGE,
                            page_size: page(),
                            kind: BackingKind::SealedMemfd,
                        },
                    ),
                    MapOp::ReserveArch { start_page, pages } => {
                        let range = GpaRange::from_start_len(
                            Gpa::new(start_page * PAGE),
                            pages * PAGE,
                        )
                        .unwrap();
                        map.reserve_arch(range, ArchReserveKind::Mmio32Hole)
                    }
                    MapOp::AddRegion {
                        id,
                        start_page,
                        pages,
                        backing,
                        offset_page,
                        is_vmem,
                        slot_pages,
                    } => {
                        let range = GpaRange::from_start_len(
                            Gpa::new(start_page * PAGE),
                            pages * PAGE,
                        )
                        .unwrap();
                        let kind = if is_vmem {
                            RegionKind::VirtioMem {
                                slot_size: NonZeroU64::new(slot_pages * PAGE).unwrap(),
                            }
                        } else {
                            RegionKind::Ram
                        };
                        map.add_region(
                            range,
                            RegionRecord {
                                id: RegionId::new(id),
                                kind,
                                backing: BackingId::new(backing),
                                backing_offset: offset_page * PAGE,
                                access: MemoryAccess::ReadWrite,
                            },
                        )
                    }
                    MapOp::RemoveRegion { id } => {
                        map.remove_region(RegionId::new(id)).map(|(next, _, _)| next)
                    }
                    MapOp::AttachRegionSlot { id } => map
                        .attach_region_slot(RegionId::new(id), candidates.clone())
                        .map(|(next, _)| next),
                    MapOp::ActivateVmemSlot { id, slot_idx } => map
                        .activate_virtio_mem_slot(RegionId::new(id), slot_idx, candidates.clone())
                        .map(|(next, _)| next),
                    MapOp::ReleaseSlot { idx } => {
                        let current: Vec<MemslotId> = map.slots().map(|(id, _)| id).collect();
                        if current.is_empty() {
                            continue;
                        }
                        map.release_slot(current[idx % current.len()])
                            .map(|(next, _)| next)
                    }
                };

                if let Ok(updated) = next {
                    prop_assert_eq!(updated.check_integrity(), Ok(()));
                    // Pairwise non-overlap across all GPA entries (invariant I1).
                    let ranges: Vec<GpaRange> =
                        updated.gpa_ledger.records().map(|(r, _)| r).collect();
                    for pair in ranges.windows(2) {
                        prop_assert!(pair[0].last() < pair[1].start());
                        prop_assert!(!pair[0].overlaps(&pair[1]));
                    }
                    // Verify region entries match GpaEntry::Region cleanly.
                    for (r, rec) in updated.regions() {
                        prop_assert_eq!(updated.region(rec.id), Some((r, rec)));
                    }
                    map = updated;
                }
            }

            // Serde roundtrip (invariant I6).
            let json = serde_json::to_string(&map).unwrap();
            let decoded: MemoryMap = serde_json::from_str(&json).unwrap();
            prop_assert_eq!(decoded, map);
            let _ = GpaEntry::ArchReserved(ArchReserveKind::BootLow);
        }
    }
}
