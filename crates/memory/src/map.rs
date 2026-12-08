use core::num::NonZeroU64;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::RangeInclusive;

use primitive::{Gpa, GpaRange, IdLedger, IdLedgerError, MemslotId, RangeLedger, RangeLedgerError};
use serde::{Deserialize, Serialize};

use crate::geometry::slot_count;
use crate::id::{BackingId, RegionId};
use crate::pow2::Pow2;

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
        let count = slot_count(range, slot_size).ok_or(MapError::SlotCountOverflow {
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
                    let count =
                        slot_count(range, slot_size).ok_or(MapError::SlotCountOverflow {
                            region,
                            range,
                            slot_size: slot_size.get(),
                        })?;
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
            if slot_count(range, slot_size).is_none() {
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
