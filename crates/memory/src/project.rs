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

#[cfg(test)]
mod tests {
    use core::num::NonZeroU64;

    use primitive::{Gpa, GpaRange, MemslotId};
    use proptest::collection::vec;
    use proptest::strategy::Strategy;
    use proptest::{prop_assert, prop_assert_eq, prop_oneof, proptest};

    use super::{
        ApplyError, MemslotDiff, MemslotSpec, MemslotTable, apply_memslot_diff, diff_memslots,
        project_memslots,
    };
    use crate::id::{BackingId, RegionId};
    use crate::map::{BackingKind, BackingSpec, MemoryAccess, MemoryMap, RegionKind, RegionRecord};
    use crate::pow2::Pow2;

    const PAGE: u64 = 4096;

    fn page() -> Pow2 {
        Pow2::new(PAGE).unwrap()
    }

    #[test]
    fn replacements_and_apply_errors() {
        let r0 = GpaRange::from_start_len(Gpa::new(0), 2 * PAGE).unwrap();
        let r1 = GpaRange::from_start_len(Gpa::new(4 * PAGE), 2 * PAGE).unwrap();
        let r_overlap = GpaRange::from_start_len(Gpa::new(PAGE), 2 * PAGE).unwrap();
        let r_disjoint = GpaRange::from_start_len(Gpa::new(8 * PAGE), PAGE).unwrap();

        let s0_old = MemslotSpec {
            range: r0,
            backing: BackingId::new(0),
            backing_offset: 0,
            read_only: false,
        };
        let s0_new = MemslotSpec {
            range: r0,
            backing: BackingId::new(1),
            backing_offset: 0,
            read_only: false,
        };
        let s1 = MemslotSpec {
            range: r1,
            backing: BackingId::new(0),
            backing_offset: 0,
            read_only: true,
        };
        let s2_disjoint = MemslotSpec {
            range: r_disjoint,
            backing: BackingId::new(0),
            backing_offset: 0,
            read_only: false,
        };

        let old: MemslotTable = [
            (MemslotId::new(0), s0_old.clone()),
            (MemslotId::new(1), s1.clone()),
        ]
        .into_iter()
        .collect();
        let new: MemslotTable = [
            (MemslotId::new(0), s0_new.clone()),
            (MemslotId::new(2), s2_disjoint.clone()),
        ]
        .into_iter()
        .collect();

        let diff = diff_memslots(&old, &new);
        assert_eq!(diff.deletes, vec![MemslotId::new(0), MemslotId::new(1)]);
        assert_eq!(
            diff.creates,
            vec![
                (MemslotId::new(0), s0_new.clone()),
                (MemslotId::new(2), s2_disjoint),
            ]
        );
        // Only slot 0 overlaps a deleted range; slot 2 is disjoint.
        assert_eq!(diff.replacements(&old), vec![(MemslotId::new(0), s0_new)]);
        assert_eq!(apply_memslot_diff(&old, &diff), Ok(new));

        // ApplyError::MissingSlot
        assert_eq!(
            apply_memslot_diff(
                &old,
                &MemslotDiff {
                    deletes: vec![MemslotId::new(9)],
                    creates: vec![],
                },
            ),
            Err(ApplyError::MissingSlot(MemslotId::new(9)))
        );

        // ApplyError::SlotExists
        assert_eq!(
            apply_memslot_diff(
                &old,
                &MemslotDiff {
                    deletes: vec![],
                    creates: vec![(MemslotId::new(0), s0_old)],
                },
            ),
            Err(ApplyError::SlotExists(MemslotId::new(0)))
        );

        // ApplyError::RangeOverlap
        assert_eq!(
            apply_memslot_diff(
                &old,
                &MemslotDiff {
                    deletes: vec![],
                    creates: vec![(
                        MemslotId::new(5),
                        MemslotSpec {
                            range: r_overlap,
                            backing: BackingId::new(0),
                            backing_offset: 0,
                            read_only: false,
                        },
                    )],
                },
            ),
            Err(ApplyError::RangeOverlap {
                slot: MemslotId::new(5),
                range: r_overlap,
                existing_slot: MemslotId::new(0),
                existing_range: r0,
            })
        );
    }

    #[derive(Debug, Clone)]
    enum StepOp {
        AddRegion {
            id: u32,
            start_page: u64,
            pages: u64,
            offset_page: u64,
            is_vmem: bool,
            slot_pages: u64,
            read_only: bool,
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

    fn step_op_strategy() -> impl Strategy<Value = StepOp> {
        prop_oneof![
            (
                0u32..10,
                0u64..48,
                1u64..=8,
                0u64..16,
                proptest::bool::ANY,
                1u64..=4,
                proptest::bool::ANY,
            )
                .prop_map(
                    |(id, start_page, pages, offset_page, is_vmem, slot_pages, read_only)| {
                        StepOp::AddRegion {
                            id,
                            start_page,
                            pages,
                            offset_page,
                            is_vmem,
                            slot_pages,
                            read_only,
                        }
                    },
                ),
            (0u32..10).prop_map(|id| StepOp::RemoveRegion { id }),
            (0u32..10).prop_map(|id| StepOp::AttachRegionSlot { id }),
            (0u32..10, 0u32..6)
                .prop_map(|(id, slot_idx)| StepOp::ActivateVmemSlot { id, slot_idx }),
            (0usize..16).prop_map(|idx| StepOp::ReleaseSlot { idx }),
        ]
    }

    proptest! {
        #[test]
        fn diff_and_apply_preserve_projection_consistency(ops in vec(step_op_strategy(), 0..64)) {
            let candidates = MemslotId::new(0)..=MemslotId::new(31);
            let mut map = MemoryMap::new()
                .add_backing(
                    BackingId::new(0),
                    BackingSpec {
                        size: 32 * PAGE,
                        page_size: page(),
                        kind: BackingKind::SealedMemfd,
                    },
                )
                .unwrap();

            for op in ops {
                let next = match op {
                    StepOp::AddRegion {
                        id,
                        start_page,
                        pages,
                        offset_page,
                        is_vmem,
                        slot_pages,
                        read_only,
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
                        let access = if read_only {
                            MemoryAccess::ReadOnly
                        } else {
                            MemoryAccess::ReadWrite
                        };
                        map.add_region(
                            range,
                            RegionRecord {
                                id: RegionId::new(id),
                                kind,
                                backing: BackingId::new(0),
                                backing_offset: offset_page * PAGE,
                                access,
                            },
                        )
                    }
                    StepOp::RemoveRegion { id } => {
                        map.remove_region(RegionId::new(id)).map(|(next, _, _)| next)
                    }
                    StepOp::AttachRegionSlot { id } => map
                        .attach_region_slot(RegionId::new(id), candidates.clone())
                        .map(|(next, _)| next),
                    StepOp::ActivateVmemSlot { id, slot_idx } => map
                        .activate_virtio_mem_slot(RegionId::new(id), slot_idx, candidates.clone())
                        .map(|(next, _)| next),
                    StepOp::ReleaseSlot { idx } => {
                        let current: Vec<MemslotId> = map.slots().map(|(id, _)| id).collect();
                        if current.is_empty() {
                            continue;
                        }
                        map.release_slot(current[idx % current.len()])
                            .map(|(next, _)| next)
                    }
                };

                if let Ok(updated) = next {
                    let old_proj = project_memslots(&map);
                    let new_proj = project_memslots(&updated);
                    let diff = diff_memslots(&old_proj, &new_proj);
                    prop_assert_eq!(apply_memslot_diff(&old_proj, &diff), Ok(new_proj.clone()));

                    // Projected memslots must be pairwise disjoint.
                    let mut ranges: Vec<GpaRange> =
                        new_proj.values().map(|spec| spec.range).collect();
                    ranges.sort_by_key(GpaRange::start);
                    for pair in ranges.windows(2) {
                        prop_assert!(pair[0].last() < pair[1].start());
                        prop_assert!(!pair[0].overlaps(&pair[1]));
                    }

                    map = updated;
                }
            }
        }
    }
}
