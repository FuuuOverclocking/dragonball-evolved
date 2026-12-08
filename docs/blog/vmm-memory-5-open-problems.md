# Open problems: publishing views, reclaiming memory, tracking dirty pages

Series: [Index](README.md) | Previous: [Part 4: When DMA meets discard](vmm-memory-4-dma-pinning-and-discard.md) | Next: [Part 6: Publishing and reclaiming memory views](vmm-memory-6-publish-and-reclaim.md)

**TL;DR:** Several core design choices in our memory subsystem are deliberately still open while we build our prototype and testbed. The hardest one is Q5 (publishing new memory views and reclaiming mappings under concurrent readers), where our survey showed that production VMMs avoid runtime RAM `munmap` altogether but still face real concurrency problems for hot-added regions, hot-unplugged device memory, and overlapping slot replacement. On Q9 (dirty-page tracking), we settled on KVM dirty log by default with dirty ring as a switch, while leaving the in-flight `VolatileSlice` enable boundary to formalize in TLA+; Q10 (snapshot file layout) is deferred and Q6 `virtio-mem` slot granularity awaits further S8 measurements.

> **Update (2026-12-07):** Q5 has since been finalized (decisions D1-D6) with a TLA+ specification (`docs/specs/q5/`) and S3 empirical measurements (F9-F12). The historical discussion below is preserved for context; see [Part 6: Publishing and reclaiming memory views](vmm-memory-6-publish-and-reclaim.md) for the settled design and [Theme 2, Part 4](verified-memory-4-model-checking-reclaim.md) for the TLC model-checking results.

## 1. Q5: View publication and reclaim remain the central open problem

> **Update (2026-12-07):** Q5 is now settled as a `(c) + (d)` design (VM-lifetime VA reservation for RAM, lightweight QSBR, per-region/block leases, and a unified retire protocol). See [Part 6](vmm-memory-6-publish-and-reclaim.md) and [Theme 2, Part 4](verified-memory-4-model-checking-reclaim.md).

When the guest memory map changes at runtime, active readers (virtqueue workers, emulated devices, vCPUs) must see a consistent view and never dereference unmapped host memory (invariant I3). Early in our research, we listed four candidate schemes for Q5:

- **(a) Quiesce all readers** before mutating the layout or unmapping anything.
- **(b) `Arc` + atomic swap** (Cloud Hypervisor's `GuestMemoryAtomic` on top of `arc-swap`), keeping old regions alive via reference counting.
- **(c) Epoch / RCU** (QEMU's BQL-serialized writer, RCU-read `FlatView`, and `call_rcu` deferred teardown).
- **(d) VM-lifetime VA reservation (hypothesis H1)**, where virtual address ranges are reserved for the whole VM lifetime and never `munmap`ed at runtime; reclaim happens via page discard and memslot changes.

Our M0 survey revealed an unexpected convergence across all three reference VMMs: **none of them actually calls `munmap` on guest RAM when shrinking memory at runtime.**

- Firecracker freezes `GuestMemoryMmap` after boot/restore and never calls `munmap` on RAM at runtime (`firecracker/src/vmm/src/vstate/memory.rs:305-317`).
- Cloud Hypervisor's `GuestMemory::remove_region` (`cloud-hypervisor/vm-allocator/src/guest_memory.rs:499`) has zero production callers; RAM shrink uses in-place discard.
- QEMU reserves `max_length` virtual address space for resizeable `RAMBlock`s and `virtio-mem`, discarding blocks in place until device unrealize (`qemu/system/physmem.c:2018-2070`, `qemu/hw/virtio/virtio-mem.c:473-484`).

We also audited `vm-memory`'s `GuestMemoryAtomic` (`vm-memory-0.18.0/src/atomic.rs:28-148`) and `arc-swap 1.9.3` to understand candidate (b) closely. When a writer calls `guard.replace(new_map)`, `ArcSwap::store` calls `Debt::pay_all` (`arc-swap-1.9.3/src/debt/mod.rs:81-114`), converting active per-thread reader borrows into strong `Arc` references and returning immediately **without waiting for old readers to exit**. That means `GuestMemoryAtomic` gives no deterministic drain barrier: if a worker holds a `GuestMemoryLoadGuard` across blocking I/O, old `MmapRegion`s remain mapped indefinitely, and any raw HVA escape hatch (`get_host_address()`, `MmapRegion::as_ptr()`) bypasses `Arc` refcounting completely (`vm-memory-0.18.0/src/mmap/unix.rs:317,416-433`).

So Q5 is not really "how do we `munmap` shrinking RAM safely?" -- H1 already eliminates that case. The genuinely hard pieces that remain open for M1/M2 are:

1. **Publishing newly added regions** (for example ACPI DIMM hotplug) to running device workers without blocking the data path and without Cloud Hypervisor's unrecoverable observer callbacks (`cloud-hypervisor/vmm/src/device_manager.rs:898,908`).
2. **Reclaiming hot-unplugged device-backed memory** (`virtio-pmem` and VFIO BARs). In Cloud Hypervisor and Firecracker, those regions stay outside `GuestMemory` so only KVM vCPUs access them, allowing safe `munmap` right after deleting the KVM memslot (relying on KVM's internal SRCU, `firecracker/src/vmm/src/devices/virtio/pmem/device.rs:286-290`, `firecracker/src/vmm/src/vfio.rs:1255-1279`). Because we decided at M0 to try putting `virtio-pmem` inside the primary memory graph (tested in S9), we have to verify how unplugging it interacts with workers and DMA views.
3. **vCPU suppression during overlapping slot replacement.** As finding F3 showed (600/600 transition holes observed via `MmioRead`), replacing a live memslot's backing requires suppressing vCPUs, a protocol guarantee that the guest cannot touch the GPA, or an explicit MMIO fallback.

We will decide Q5 at the M2 decision gate after implementing and comparing candidates (b) and (d) side-by-side in testbed scenario S3, backed by a TLA+ specification.

## 2. Q9: Dirty-page tracking (decided mechanism, open protocol edges)

Live precopy migration and differential snapshots depend on invariant I5: every write to guest memory during tracking must be recorded by at least one source. The complete dirty set is the union of up to four sources: KVM (guest CPU writes), VMM userspace writes (emulated devices and I/O completions), vhost-user shared logs, and (in a future milestone, `docs/scope.md` 0.3) VFIO hardware DMA logging.

At our M0 review, we **decided** the KVM side:

- **Default:** KVM dirty log bitmap using `KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2` (`KVM_DIRTY_LOG_MANUAL_PROTECT_ENABLE`, optionally with `KVM_DIRTY_LOG_INITIALLY_SET`), calling `KVM_CLEAR_DIRTY_LOG` to re-protect pages and flush remote TLBs **before** reading page contents (`linux/virt/kvm/kvm_main.c:2414-2448`, `linux/Documentation/virt/kvm/api.rst:8402-8443`).
- **Configuration switch:** KVM dirty ring (`KVM_CAP_DIRTY_LOG_RING` / `_ACQ_REL`), because dirty rings benefit only a subset of workloads and must be configured statically before any vCPU is created (`linux/Documentation/virt/kvm/api.rst:8910-8916`). On x86, dirty ring and dirty bitmap are mutually exclusive (`linux/arch/x86/kvm/Kconfig:27-28`, `linux/virt/kvm/dirty_ring.c:24-29`), and reading the ring does not flush Intel PML buffers -- userspace must kick vCPUs out of `KVM_RUN` first (`linux/Documentation/virt/kvm/api.rst:8962-8968`).

Our survey documented a long list of dirty-tracking traps to avoid:

| Pitfall | Where it appears | Consequence / mitigation |
| :--- | :--- | :--- |
| `KVM_CAP_MANUAL_DIRTY_LOG_PROTECT` v1 | `linux/Documentation/virt/kvm/api.rst:8438-8442` | Serious kernel bug; never use v1, always require `PROTECT2`. |
| Non-manual `KVM_GET_DIRTY_LOG` copy failure | `linux/virt/kvm/kvm_main.c:2346-2350` | Clears bitmap before `copy_to_user`, corrupting dirty state if copy fails. |
| Deleting a tracked memslot | `linux/virt/kvm/kvm_main.c:1766-1767`, `qemu/accel/kvm/kvm-all.c:1691-1703` | Frees dirty bitmap immediately and drops unharvested writes ("Let's cross the fingers"). Freeze layout during migration and reply `VIRTIO_MEM_RESP_BUSY` to `virtio-mem`. |
| `vm-memory` `ReadVolatile` error marking | `vm-memory-0.18.0/src/io.rs:227-251`, `firecracker/src/vmm/clippy.toml:9-20` | Marks the whole slice dirty on read failure, corrupting UFFD snapshots; Firecracker bans four `vm-memory` read methods via Clippy. |
| `vm-memory` `AtomicBitmap` | `vm-memory-0.18.0/src/bitmap/backend/atomic_bitmap.rs:41-96` | Per-bit `SeqCst` `fetch_or` hotspot, no runtime enable toggle, `enlarge` requires `&mut self`. |
| Snapshot write failure / post-pause drain | `firecracker/src/vmm/src/vstate/vm.rs:619-663`, `cloud-hypervisor/vmm/src/lib.rs:1898-1914` | Write dirty bits back on save error so next diff does not lose pages; run a final `dirty_log()` round after pausing and draining async/vhost-user workers. |
| IOMMUFD `GET_DIRTY_BITMAP` on split huge IOPTE | `linux/include/uapi/linux/iommufd.h:875-879` | Fails and leaves dirty state unknown, forcing a full tracking restart. |

What remains **open** in Q9 is the concurrency boundary for turning tracking on dynamically in userspace: if a device worker already holds a `VolatileSlice` when tracking transitions from off to on, how do we prove that no in-flight write slips past both the initial pass and the first dirty bitmap? Our survey suggested a custom `Bitmap` implementation backed by an atomic enable flag plus word-merged `fetch_or` (avoiding snapshot rebuilds and `AtomicBitmap`'s per-bit `SeqCst`), combined with a full-dirty first pass or barrier -- and we plan to specify that exact handoff in TLA+ (M3) before implementing precopy.

## 3. Deferred and pending: Q10 snapshots and Q6 slot granularity

Two remaining questions are explicitly deferred or awaiting further measurement:

- **Q10 (snapshots, migration, and hot upgrade) is deferred** from our M0 review. Sparse export (`SEEK_DATA`/`SEEK_HOLE`) stays as a practical capability, and we are open to storing memory in multiple files per backing rather than forcing one monolithic file. Incremental snapshots and snapshot trees need deeper host filesystem support and are out of scope for now. Two survey patterns remain strong candidates when we return to Q10: Firecracker-style pure cross-component restore checks (`VirtioMemState::validate_layout`, `firecracker/src/vmm/src/devices/virtio/mem/persist.rs:38-94`) and QEMU's `early_migration` transfer of `virtio-mem` size and bitmap before RAM content (`qemu/hw/virtio/virtio-mem.c:1285-1309`).
- **Q6 `virtio-mem` slot granularity is open.** We decided on coarse dynamic slots (`block < slot < region`, inspired by Firecracker's 128 MiB slots aligned to `64 * host_page_size` for word-aligned dirty bitmaps, `firecracker/src/vmm/src/vmm_config/memory_hotplug.rs:59-102`, and QEMU's `>= 1 GiB` `dynamic-memslots`, `qemu/hw/virtio/virtio-mem.c:87,376-460`). Findings F4 and F5 already show that disabling `SLOT_ZAP_ALL` removes the global refault cliff and modern Linux handles hundreds of slots at flat ioctl latency; picking the exact slot size awaits the rest of scenario S8 (including dirty-bitmap memory overhead and old-kernel 509-slot compatibility).

## 4. What our testbed will build next

With Q5 now settled through TLA+ (`docs/specs/q5/`) and scenario S3 (`crates/vmm/src/memlab/s3_reclaim.rs`, findings F9-F12), the next steps move from research probes into the production crate (`crates/memory`):

1. **Create the pure decision layer in `crates/memory`** (`MemoryMap` on top of `RangeLedger`/`IdLedger`, `project_memslots`, diff producing ordered slot operations, and pure `RetireState::step`, backed by property tests for I1, I2, I6, and R2) and wire it into `memlab` to drive **S2** (runtime hot-add while a vCPU runs).
2. **Close the remaining protocol specs and probes:** write TLA+ specifications for Q7 hot-add handshakes and Q9 dirty-tracking enable boundaries, finish S5/S7/S8/S9, and probe real `FOLL_PIN | FOLL_LONGTERM` / VFIO unplug behavior.

Next, [Part 6](vmm-memory-6-publish-and-reclaim.md) presents the settled Q5 design and S3 measurements in full, before Theme 2 turns to how we verify and structure this architecture in Rust.

## Takeaways

- All three reference VMMs avoid runtime `munmap` when shrinking guest RAM, narrowing Q5 to hot-add view publication, hot-unplugged device memory (`virtio-pmem`/VFIO BAR), and vCPU suppression during overlapping slot replacement.
- `GuestMemoryAtomic` (`arc-swap`) returns immediately from `replace()` without waiting for old readers to drain, so it provides lock-free reads but no deterministic reclaim barrier.
- We chose KVM `MANUAL_DIRTY_LOG_PROTECT2` as our default dirty-tracking mechanism (dirty ring as a pre-vCPU config switch), and must freeze layout changes in the decision layer during migration because deleting a tracked memslot drops dirty bits.
- Snapshot layout (Q10) is deferred, `virtio-mem` slot granularity (Q6) awaits full S8 data, and Q5 is now settled via TLA+ and S3 in [Part 6](vmm-memory-6-publish-and-reclaim.md).

## References

- Dragonball Evolved docs and code: `docs/scope.md` (0.3), `docs/specs/q5/`, `crates/vmm/src/memlab/{s3_reclaim.rs,s4_replace_slot.rs,s8_slots.rs}`, `crates/memory`
- QEMU 11.1.92: `qemu/system/physmem.c:2018-2070`, `qemu/hw/virtio/virtio-mem.c:87,376-460,473-484,1285-1309`, `qemu/accel/kvm/kvm-all.c:1691-1703`
- Cloud Hypervisor: `cloud-hypervisor/vm-allocator/src/guest_memory.rs:499`, `cloud-hypervisor/vmm/src/device_manager.rs:898,908`, `cloud-hypervisor/vmm/src/lib.rs:1898-1914`
- Firecracker: `firecracker/src/vmm/src/vstate/memory.rs:305-317`, `firecracker/src/vmm/src/vstate/vm.rs:619-663`, `firecracker/src/vmm/src/vmm_config/memory_hotplug.rs:59-102`, `firecracker/src/vmm/src/devices/virtio/mem/persist.rs:38-94`, `firecracker/src/vmm/src/devices/virtio/pmem/device.rs:286-290`, `firecracker/src/vmm/src/vfio.rs:1255-1279`, `firecracker/src/vmm/clippy.toml:9-20`
- `vm-memory` & `arc-swap`: `vm-memory-0.18.0/src/atomic.rs:28-148`, `vm-memory-0.18.0/src/mmap/unix.rs:317,416-433`, `vm-memory-0.18.0/src/io.rs:227-251`, `vm-memory-0.18.0/src/bitmap/backend/atomic_bitmap.rs:41-96`, `arc-swap-1.9.3/src/debt/mod.rs:81-114`
- Linux: `linux/Documentation/virt/kvm/api.rst:8402-8443,8897-8968`, `linux/virt/kvm/kvm_main.c:1766-1767,2346-2350,2414-2448`, `linux/virt/kvm/dirty_ring.c:24-29`, `linux/arch/x86/kvm/Kconfig:27-28`, `linux/drivers/virtio/virtio_mem.c:2476-2512`, `linux/include/uapi/linux/iommufd.h:875-879`
