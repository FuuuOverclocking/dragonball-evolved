use std::collections::BTreeMap;

use primitive::{GpaRange, MemslotId};

use crate::geometry::slot_range;
use crate::id::BackingId;
use crate::map::{MemoryAccess, MemoryMap, RegionKind, SlotOwner};

/// Pure projection of one active KVM memslot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemslotSpec {
    pub range: GpaRange,
    pub backing: BackingId,
    pub backing_offset: u64,
    pub read_only: bool,
}

/// Ordered map of active KVM memslot specifications keyed by [`MemslotId`].
pub type MemslotTable = BTreeMap<MemslotId, MemslotSpec>;

/// Ordered sequence of KVM memslot updates transitioning an old table to a new table.
///
/// The shell must execute all `deletes` strictly before any `creates`. Updating an existing
/// slot ID's specification is represented as a delete followed by a create because KVM rejects
/// in-place `userspace_addr` changes with `EINVAL`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemslotDiff {
    pub deletes: Vec<MemslotId>,
    pub creates: Vec<(MemslotId, MemslotSpec)>,
}

/// Errors returned by the pure KVM slot-table model [`apply_memslot_diff`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ApplyError {
    #[error("cannot delete missing memslot {0:?}")]
    MissingSlot(MemslotId),
    #[error("memslot {0:?} already exists (KVM EEXIST)")]
    SlotExists(MemslotId),
    #[error(
        "memslot {slot:?} range {range:?} overlaps existing memslot {existing_slot:?} range {existing_range:?} (KVM EEXIST)"
    )]
    RangeOverlap {
        slot: MemslotId,
        range: GpaRange,
        existing_slot: MemslotId,
        existing_range: GpaRange,
    },
}

/// Projects all active slot bindings of `map` into a [`MemslotTable`].
///
/// Regions without an active slot binding are excluded from the projection.
pub fn project_memslots(map: &MemoryMap) -> MemslotTable {
    let mut table = MemslotTable::new();
    for (slot_id, &owner) in map.slots() {
        let spec = match owner {
            SlotOwner::Region(id) => {
                let (range, record) = map
                    .region(id)
                    .expect("MemoryMap integrity guarantees region exists for active slot");
                MemslotSpec {
                    range,
                    backing: record.backing,
                    backing_offset: record.backing_offset,
                    read_only: record.access == MemoryAccess::ReadOnly,
                }
            }
            SlotOwner::VirtioMemSlot { region, slot_idx } => {
                let (region_range, record) = map.region(region).expect(
                    "MemoryMap integrity guarantees virtio-mem region exists for active slot",
                );
                let RegionKind::VirtioMem { slot_size } = record.kind else {
                    unreachable!(
                        "MemoryMap integrity guarantees VirtioMemSlot binds a VirtioMem region"
                    );
                };
                let gpa_range = slot_range(region_range, slot_size, slot_idx).expect(
                    "MemoryMap integrity guarantees virtio-mem slot index lies within slot_count",
                );
                let delta = gpa_range.start().raw() - region_range.start().raw();
                let backing_offset = record
                    .backing_offset
                    .checked_add(delta)
                    .expect("MemoryMap integrity guarantees region fits inside backing");
                MemslotSpec {
                    range: gpa_range,
                    backing: record.backing,
                    backing_offset,
                    read_only: record.access == MemoryAccess::ReadOnly,
                }
            }
        };
        table.insert(slot_id, spec);
    }
    table
}

/// Computes a deterministic, ordered [`MemslotDiff`] transforming `old` into `new`.
pub fn diff_memslots(old: &MemslotTable, new: &MemslotTable) -> MemslotDiff {
    let mut deletes = Vec::new();
    for (&id, old_spec) in old {
        if new.get(&id) != Some(old_spec) {
            deletes.push(id);
        }
    }

    let mut creates = Vec::new();
    for (&id, new_spec) in new {
        if old.get(&id) != Some(new_spec) {
            creates.push((id, new_spec.clone()));
        }
    }

    MemslotDiff { deletes, creates }
}

impl MemslotDiff {
    /// Returns `true` when there are no slots to delete or create.
    pub fn is_empty(&self) -> bool {
        self.deletes.is_empty() && self.creates.is_empty()
    }

    /// Returns created slots whose GPA range overlaps at least one slot deleted from `old`.
    ///
    /// Such transitions expose a transient hole to an active guest and must be handled according
    /// to the owning device's declared `on_violation` semantics.
    pub fn replacements(&self, old: &MemslotTable) -> Vec<(MemslotId, MemslotSpec)> {
        let deleted_ranges: Vec<GpaRange> = self
            .deletes
            .iter()
            .filter_map(|id| old.get(id).map(|spec| spec.range))
            .collect();

        self.creates
            .iter()
            .filter(|(_, create_spec)| {
                deleted_ranges
                    .iter()
                    .any(|del_range| del_range.overlaps(&create_spec.range))
            })
            .cloned()
            .collect()
    }
}

/// Pure model of KVM's memslot table rules used to verify invariant I2.
///
/// Applies `diff.deletes` first and then `diff.creates`, rejecting deletes of absent slots,
/// duplicate slot IDs, and GPA overlaps with remaining slots.
pub fn apply_memslot_diff(
    table: &MemslotTable,
    diff: &MemslotDiff,
) -> Result<MemslotTable, ApplyError> {
    let mut next = table.clone();

    for &id in &diff.deletes {
        if next.remove(&id).is_none() {
            return Err(ApplyError::MissingSlot(id));
        }
    }

    for (id, spec) in &diff.creates {
        if next.contains_key(id) {
            return Err(ApplyError::SlotExists(*id));
        }
        if let Some((&existing_slot, existing_spec)) = next
            .iter()
            .find(|(_, existing)| existing.range.overlaps(&spec.range))
        {
            return Err(ApplyError::RangeOverlap {
                slot: *id,
                range: spec.range,
                existing_slot,
                existing_range: existing_spec.range,
            });
        }
        next.insert(*id, spec.clone());
    }

    Ok(next)
}
