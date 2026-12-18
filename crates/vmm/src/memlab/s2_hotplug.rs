//! Scenario S2: runtime hot-add and `virtio-mem` plug/retire driven by `crates/memory`'s pure
//! decision layer.

use std::collections::VecDeque;
use std::ptr::NonNull;

use memory::{
    Action, BackingKind, BackingSpec, Fact, HostGeometry, MemoryAccess, MemoryMap, MemslotDiff,
    OnViolation, Projection, RegionKind, RegionRecord, RetireRequest, RetireState, RetireTarget,
    SlotOwner, VirtioMemConfig,
};
use primitive::{BackingId, Gpa, GpaRange, MemslotId, Pow2, RegionId, VcpuId};

use crate::kvm::MemslotFlags;
use crate::memlab::backing::PAGE_SIZE;
use crate::memlab::guest::{InitialSlot, Lab};
use crate::memlab::interp::Interp;
use crate::memlab::{guest, interp};

const MIB: u64 = 1 << 20;
const MMIO_SENTINEL: u32 = 0x5e5e_5e5e;

fn page_pow2() -> Pow2 {
    Pow2::new(PAGE_SIZE as u64).unwrap()
}

fn slot_candidates() -> std::ops::RangeInclusive<MemslotId> {
    MemslotId::new(0)..=MemslotId::new(31)
}

/// Builds a boot [`MemoryMap`] with one sealed-memfd backing of `total_bytes` and boot RAM at
/// `[0, 1 MiB)` bound to a memslot.
fn boot_map(total_bytes: u64) -> MemoryMap {
    let map = MemoryMap::new()
        .add_backing(
            BackingId::new(0),
            BackingSpec {
                size: total_bytes,
                page_size: page_pow2(),
                kind: BackingKind::SealedMemfd,
            },
        )
        .unwrap()
        .add_region(
            GpaRange::from_start_len(0.into(), MIB).unwrap(),
            RegionRecord {
                id: RegionId::new(0),
                kind: RegionKind::Ram,
                backing: BackingId::new(0),
                backing_offset: 0,
                access: MemoryAccess::ReadWrite,
            },
        )
        .unwrap();
    let (map, _) = map
        .attach_region_slot(RegionId::new(0), slot_candidates())
        .unwrap();
    map
}

/// Converts a pure [`memory::MemslotTable`] projection into `Lab::new`'s initial slot descriptors.
///
/// Testbed convention: reservation VA offset equals the backing file offset (`res_offset == backing_offset`).
fn initial_slots_from_map(map: &MemoryMap) -> Vec<InitialSlot> {
    memory::project_memslots(map)
        .into_iter()
        .map(|(slot, spec)| InitialSlot {
            slot,
            gpa: spec.range,
            res_offset: usize::try_from(spec.backing_offset).unwrap(),
            file_offset: spec.backing_offset,
        })
        .collect()
}

/// Applies a pure [`MemslotDiff`] to `lab`, executing all deletes strictly before creates.
fn apply_diff(lab: &mut Lab, diff: &MemslotDiff) -> Vec<(MemslotId, NonNull<u8>)> {
    for &slot in &diff.deletes {
        lab.vm().delete_memslot(slot).unwrap();
    }

    let mut created = Vec::with_capacity(diff.creates.len());
    for (slot, spec) in &diff.creates {
        let offset = usize::try_from(spec.backing_offset).unwrap();
        let len = usize::try_from(spec.range.len()).unwrap();
        let host = lab.map_shared(offset, spec.backing_offset, len);
        let flags = MemslotFlags {
            log_dirty_pages: false,
            read_only: spec.read_only,
        };
        // SAFETY: `lab` owns the VM-lifetime `Reservation` (dropped after `KvmVm`) and never
        // unmaps sub-ranges, so `host` stays valid until this slot is deleted or `lab` drops.
        unsafe { lab.vm().set_memslot(*slot, spec.range, host, flags) }.unwrap();
        created.push((*slot, host));
    }
    created
}

#[test]
fn s2_hot_add_region_via_pure_diff() {
    const TOTAL_BYTES: u64 = 8 * MIB;
    const TARGET_GPA: Gpa = Gpa::new(4 * MIB);
    const MAGIC: u32 = 0xC0FF_EE00;

    let entry = 0x1000.into();
    let map0 = boot_map(TOTAL_BYTES);
    let initial_slots = initial_slots_from_map(&map0);

    let (mut lab, boot_ptrs) = Lab::new(
        "memlab-s2-hot-add",
        TOTAL_BYTES,
        usize::try_from(TOTAL_BYTES).unwrap(),
        &initial_slots,
        |vm| vm.disable_slot_zap_all().unwrap(),
    );

    let code = interp::program(entry);
    // SAFETY: `boot_ptrs[0]` is mapped writable for 1 MiB and the vCPU has not started yet.
    unsafe { guest::write_bytes(boot_ptrs[0], usize::try_from(entry.raw()).unwrap(), &code) };

    let mut interp = Interp::new(lab.create_vcpu(VcpuId::new(0), entry));

    // 1. Before hot-add, reading 0x40_0000 traps as MMIO and returns the sentinel.
    let before = interp.read(TARGET_GPA);
    assert_eq!(before, MMIO_SENTINEL);
    assert_eq!(interp.mmio_exits(), 1);

    // 2. Add a 2 MiB DIMM region at [4 MiB, 6 MiB) in the pure MemoryMap and attach a slot.
    let dimm_range = GpaRange::from_start_len(TARGET_GPA, 2 * MIB).unwrap();
    let map1 = map0
        .add_region(
            dimm_range,
            RegionRecord {
                id: RegionId::new(1),
                kind: RegionKind::Dimm,
                backing: BackingId::new(0),
                backing_offset: 4 * MIB,
                access: MemoryAccess::ReadWrite,
            },
        )
        .unwrap();
    let (map1, dimm_slot) = map1
        .attach_region_slot(RegionId::new(1), slot_candidates())
        .unwrap();

    // 3. Diff old vs new projections: zero deletes, one create.
    let diff = memory::diff_memslots(
        &memory::project_memslots(&map0),
        &memory::project_memslots(&map1),
    );
    assert!(diff.deletes.is_empty());
    assert_eq!(diff.creates.len(), 1);
    assert_eq!(diff.creates[0].0, dimm_slot);

    // 4. Apply diff and populate host memory before the guest reads it (invariant I4).
    let created = apply_diff(&mut lab, &diff);
    assert_eq!(created.len(), 1);
    // SAFETY: `created[0].1` is a 2 MiB writable mapping and the guest is paused at PORT_GATE.
    unsafe { guest::write_bytes(created[0].1, 0, &MAGIC.to_le_bytes()) };

    // 5. Guest now observes the written value directly without an MMIO exit.
    let after = interp.read(TARGET_GPA);
    assert_eq!(after, MAGIC);
    assert_eq!(interp.mmio_exits(), 1);

    eprintln!(
        "[S2a] before={before:#010x} mmio_before=1 after={after:#010x} mmio_after={}",
        interp.mmio_exits()
    );
}

#[test]
fn s2_virtio_mem_plug_then_retire() {
    const TOTAL_BYTES: u64 = 16 * MIB;
    const VMEM_BASE: Gpa = Gpa::new(8 * MIB);
    const VMEM_LEN: u64 = 8 * MIB;
    const BLOCK_LEN: u64 = 2 * MIB;
    const PATTERN: u32 = 0xDEAD_BEEF;

    let entry = 0x1000.into();
    let geom = memory::validate_virtio_mem_config(
        &VirtioMemConfig {
            base: VMEM_BASE,
            region_size: VMEM_LEN,
            block_size: BLOCK_LEN,
            slot_size: BLOCK_LEN,
        },
        &HostGeometry {
            host_page_size: page_pow2(),
            backing_page_size: page_pow2(),
            arch_min_block_size: Pow2::new(BLOCK_LEN).unwrap(),
            slot_budget: 32,
        },
    )
    .unwrap();
    assert_eq!(geom.slot_count, 4);

    // Register boot RAM and the virtio-mem region (with no dynamic slots active yet).
    let map0 = boot_map(TOTAL_BYTES)
        .add_region(
            geom.range,
            RegionRecord {
                id: RegionId::new(1),
                kind: RegionKind::VirtioMem {
                    slot_size: geom.slot_size,
                },
                backing: BackingId::new(0),
                backing_offset: VMEM_BASE.raw(),
                access: MemoryAccess::ReadWrite,
            },
        )
        .unwrap();

    let initial_slots = initial_slots_from_map(&map0);
    assert_eq!(initial_slots.len(), 1);

    let (mut lab, boot_ptrs) = Lab::new(
        "memlab-s2-vmem-retire",
        TOTAL_BYTES,
        usize::try_from(TOTAL_BYTES).unwrap(),
        &initial_slots,
        |vm| vm.disable_slot_zap_all().unwrap(),
    );

    let code = interp::program(entry);
    // SAFETY: `boot_ptrs[0]` is mapped writable for 1 MiB and the vCPU has not started yet.
    unsafe { guest::write_bytes(boot_ptrs[0], usize::try_from(entry.raw()).unwrap(), &code) };

    let mut interp = Interp::new(lab.create_vcpu(VcpuId::new(0), entry));

    // Activate dynamic slot 1 ([10 MiB, 12 MiB)) via pure diff.
    let (mut map, vmem_slot_id) = map0
        .activate_virtio_mem_slot(RegionId::new(1), 1, slot_candidates())
        .unwrap();
    let plug_diff = memory::diff_memslots(
        &memory::project_memslots(&map0),
        &memory::project_memslots(&map),
    );
    assert!(plug_diff.deletes.is_empty());
    assert_eq!(plug_diff.creates.len(), 1);
    let created = apply_diff(&mut lab, &plug_diff);
    let slot_host_ptr = created[0].1;

    let block_gpa = geom.slot_range(1).unwrap().start();
    let block_file_offset = block_gpa.raw();
    interp.write(block_gpa, PATTERN);
    assert_eq!(interp.read(block_gpa), PATTERN);
    assert_eq!(interp.mmio_exits(), 0);
    assert_eq!(lab.memfd().pread_u32(block_file_offset), PATTERN);
    let alloc_before = lab.memfd().allocated_bytes();

    // Retire block 1 through the pure retire state machine.
    let target = RetireTarget::VirtioMemBlocks {
        region: RegionId::new(1),
        first_block: 1,
        count: 1,
    };
    let (mut state, initial_actions) = memory::begin(RetireRequest {
        target,
        projections: [Projection::Kvm].into_iter().collect(),
        on_violation: OnViolation::Trap,
    });

    let mut queue: VecDeque<Action> = initial_actions.into();
    let mut published_without = false;
    let mut replied_completed = false;

    while let Some(action) = queue.pop_front() {
        let next_fact = match action {
            Action::PublishWithout(_) => {
                published_without = true;
                None
            }
            Action::Revoke(Projection::Kvm) => {
                let owner = SlotOwner::VirtioMemSlot {
                    region: RegionId::new(1),
                    slot_idx: 1,
                };
                let slot_id = map.slot_of(&owner).unwrap();
                assert_eq!(slot_id, vmem_slot_id);
                lab.vm().delete_memslot(slot_id).unwrap();
                Some(Fact::Revoked(Projection::Kvm))
            }
            Action::StartGracePeriod => {
                // Single-threaded testbed has no concurrent in-process readers.
                Some(Fact::GracePeriodPassed)
            }
            Action::PollLeases => {
                // No active long-lived leases in this single-threaded test.
                Some(Fact::LeasesDrained)
            }
            Action::CommitDiscard(_) => {
                lab.memfd().punch_hole(block_file_offset, BLOCK_LEN);
                // Release the memslot ID only after crossing the discard commit point.
                let (next_map, released_owner) = map.release_slot(vmem_slot_id).unwrap();
                assert_eq!(
                    released_owner,
                    SlotOwner::VirtioMemSlot {
                        region: RegionId::new(1),
                        slot_idx: 1,
                    }
                );
                map = next_map;
                Some(Fact::Discarded)
            }
            Action::ReplyCompleted => {
                replied_completed = true;
                None
            }
            other => panic!("unexpected retire action in S2 test: {other:?}"),
        };

        if let Some(fact) = next_fact {
            let (next_state, more_actions) = memory::step(state, fact).unwrap();
            state = next_state;
            queue.extend(more_actions);
        }
    }

    assert_eq!(state, RetireState::Completed { target });
    assert!(published_without);
    assert!(replied_completed);

    // Backing pages were freed by hole-punching.
    let alloc_after = lab.memfd().allocated_bytes();
    assert!(
        alloc_after < alloc_before,
        "expected allocated_bytes to drop after punch_hole: before={alloc_before}, after={alloc_after}"
    );
    assert_eq!(alloc_before - alloc_after, PAGE_SIZE as u64);

    // Violating guest access now traps as MMIO (Trap semantics).
    let after_retire = interp.read(block_gpa);
    assert_eq!(after_retire, MMIO_SENTINEL);
    assert_eq!(interp.mmio_exits(), 1);

    // Host VA reservation remains mapped (never munmapped; reads zero without SIGSEGV).
    // SAFETY: `slot_host_ptr` belongs to `lab`'s VM-lifetime reservation.
    let host_after = unsafe { guest::read_u32(slot_host_ptr, 0) };
    assert_eq!(host_after, 0);

    // Pure projection no longer contains the retired dynamic slot.
    let final_proj = memory::project_memslots(&map);
    assert!(!final_proj.contains_key(&vmem_slot_id));
    assert_eq!(final_proj.len(), 1);

    eprintln!(
        "[S2b] alloc_before={alloc_before} alloc_after={alloc_after} guest_after_retire={after_retire:#010x} mmio_exits={} host_after={host_after}",
        interp.mmio_exits()
    );
}
