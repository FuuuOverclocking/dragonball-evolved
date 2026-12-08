# When DMA meets discard: pinning, split views, and invariant I7

Series: [Index](README.md) | Previous: [Part 3: KVM memslots in practice](vmm-memory-3-kvm-memslots.md) | Next: [Part 5: Open problems](vmm-memory-5-open-problems.md)

**TL;DR:** Hardware passthrough devices using VFIO or IOMMUFD pin guest pages with `FOLL_PIN | FOLL_LONGTERM` and do not register an `mmu_notifier`, while Linux `madvise` and `fallocate(PUNCH_HOLE)` do not check whether a page is DMA-pinned before unmapping it from page tables and page cache. We demonstrated the resulting split view on Linux 7.0 using `vmsplice` page references (finding F8): after punching a hole, the guest sees a fresh zero page while the reference holder still reads the old page contents. Invariant I7 ("pages pinned for DMA are never discarded or reclaimed") is therefore a strict VMM responsibility, not a kernel guarantee.

## 1. Why Linux mm will not save you

When a VMM maps guest RAM for a passthrough PCI device through legacy VFIO Type1 (`VFIO_IOMMU_MAP_DMA`) or modern IOMMUFD (`IOMMU_IOAS_MAP` / `IOMMU_IOAS_MAP_FILE`), the kernel pins the underlying physical pages using `pin_user_pages_remote` or `pin_user_pages_fast` with `FOLL_LONGTERM` (`linux/drivers/vfio/vfio_iommu_type1.c:598,1592-1620`, `linux/drivers/iommu/iommufd/pages.c:797,939,947`). Three kernel behaviors combine here to create a silent data-corruption hazard:

1. **Neither VFIO nor IOMMUFD registers an `mmu_notifier`.** Changes to the VMM process's virtual address space or `memfd` page cache do not update hardware IOMMU page tables.
2. **Linux `madvise` and `fallocate(PUNCH_HOLE)` do not check `folio_maybe_dma_pinned()`.**
   - `madvise(MADV_DONTNEED)` checks only `VM_LOCKED` and `VM_PFNMAP` (`linux/mm/madvise.c:896-901`) and unconditionally zaps process PTEs (`linux/mm/madvise.c:875-886`, `linux/mm/memory.c:1643-1652`), which in turn triggers KVM's `mmu_notifier` to clear EPT entries.
   - `madvise(MADV_REMOVE)` and `fallocate(FALLOC_FL_PUNCH_HOLE)` run through `shmem_undo_range` and `truncate_inode_folio` (`linux/mm/madvise.c:1024-1068`, `linux/mm/shmem.c:1359-1402`, `linux/mm/truncate.c:170-178`), unconditionally unmapping the folio and evicting it from the page cache without rejecting pinned pages.
   - Even kernel documentation marks the interaction as unfinished (`linux/Documentation/core-api/pin_user_pages.rst:207-209`: "It's a TODO item here: fill in the details once that's worked out").
3. **Splitting an IOMMU mapping on unmap is forbidden.** Both VFIO Type1 v2 (`linux/drivers/vfio/vfio_iommu_type1.c:1474-1490`, `linux/include/uapi/linux/vfio.h:1679-1681`) and IOMMUFD (`linux/include/uapi/linux/iommufd.h:316-319`: "Splitting or truncating ranges is not allowed") require unmap ranges to match whole existing mapping boundaries. You cannot map a 4 GiB RAM region as one DMA mapping and later unmap a single 2 MiB `virtio-mem` block out of the middle.

When a VMM discards a pinned page without unmapping it from the IOMMU first, two bad things happen simultaneously: the old physical page stays pinned and is **not** returned to the host allocator, and the next guest CPU access faults in a **brand new physical page** while the hardware IOMMU page table still points at the **old physical page**. CPU and DMA now observe completely different memory at the same GPA.

```mermaid
sequenceDiagram
    participant Guest as Guest vCPU (EPT)
    participant VMM as VMM Process
    participant Shmem as memfd Page Cache
    participant Pin as Page Ref / IOMMU

    Guest->>Shmem: write 0x1111_1111 to page X (PFN_old)
    VMM->>Pin: pin / reference page X (holds PFN_old)
    VMM->>Shmem: fallocate(PUNCH_HOLE) on page X
    Note over Shmem,Pin: PFN_old evicted from page cache + EPT zapped, but PFN_old stays alive via pin
    Guest->>Shmem: read page X -> faults in PFN_new (zeros)
    Pin-->>Pin: still reads 0x1111_1111 from PFN_old (split view)
```

## 2. Measuring the split view without VFIO hardware (F8)

We wanted an automated testbed probe in `crates/vmm/src/memlab/s6_discard.rs` that reproduces this split view on any KVM host without requiring a passthrough PCI card.

**Host environment:** Linux `7.0.0-44-generic` (`CONFIG_HZ=1000`), `Intel(R) Xeon(R) 6982P-C`, `/sys/kernel/mm/transparent_hugepage/shmem_enabled = never`.

In `s6_page_reference_survives_punch_hole` (finding **F8**), we set up the same 4 MiB sealed `memfd` mapped into KVM as in F6/F7:

1. Our guest interpreter writes `0x1111_1111` to page `X` (GPA `0x20_0000`) and `0x2222_2222` to page `Y` (`0x20_1000`). `allocated_bytes` is `12288`.
2. The host creates a pipe and calls `libc::vmsplice` on the host mapping of page `X` (`4096` bytes). In Linux, `vmsplice` acquires a kernel page reference without copying via `iov_iter_get_pages2` (`linux/fs/splice.c:1413`), leaving the pipe holding `PFN_old`.
3. The host calls `fallocate(PUNCH_HOLE + KEEP_SIZE)` on file offset `0x20_0000` (`4096` bytes).
4. We inspect `allocated_bytes`, `pread`, guest `read(X)`, and then read the 4096 bytes back out of the pipe:

| `allocated_bytes` before / after | `pread(X)` | Guest `read(X)` | First 4 bytes read from pipe | `mmio_exits` |
| :--- | :--- | :--- | :--- | :--- |
| 12288 / 8192 | `0` | `0` | `0x1111_1111` | 0 |

Notice every detail of that result: `fallocate(PUNCH_HOLE)` did not fail; `st_blocks` dropped by 4096 bytes as the file detached `PFN_old`; both `pread` and the guest saw a fresh zero page; and the pipe still read back `0x1111_1111` from the detached physical page.

**Limitation to state plainly:** `vmsplice` uses `iov_iter_get_pages2` (a `FOLL_GET`-style page reference), not `FOLL_PIN | FOLL_LONGTERM` as used by VFIO, IOMMUFD, and `io_uring` registered buffers (`linux/io_uring/memmap.c:78`). The probe confirms that shmem hole-punching detaches referenced pages silently and splits views, but probing true `FOLL_PIN | FOLL_LONGTERM` behavior (for instance with an `io_uring` registered buffer or real VFIO hardware) remains on our unprobed list.

## 3. How production VMMs handle (or miss) invariant I7

Our M0 survey showed how easy it is to leave gaps in I7 once VFIO, `virtio-mem`, `virtio-balloon`, and `virtio-iommu` interact:

- **QEMU** tracks discard coordination with four counters (`discard_required`, `coordinated_discard_required`, `discard_disabled`, `uncoordinated_discard_disabled`, `qemu/system/physmem.c:4392-4494`), which lets VFIO coexist with `virtio-mem` (via `RamDiscardManager` block-granularity `dma_map`/`dma_unmap`, `qemu/hw/vfio/listener.c:220-329`) while silently inhibiting `virtio-balloon`. However, when a `virtio-iommu` is also attached, QEMU's VFIO listener does not register with `RamDiscardManager`, leaving a documented dangling-pin gap if a malicious guest maps a `virtio-mem` block through vIOMMU and then unplugs it (`qemu/hw/vfio/listener.c:99-125`).
- **Cloud Hypervisor** lets VFIO coexist with `virtio-mem` (without vIOMMU) by skipping static DMA mapping of the `virtio-mem` zone and mapping/unmapping per 2 MiB block via `ExternalDmaMapping` (`cloud-hypervisor/virtio-devices/src/mem.rs:533-559`). Yet two gaps appear in its code: (1) config validation checks `balloon.size < ram_size` but never rejects combining `balloon` with VFIO (`cloud-hypervisor/vmm/src/config.rs:3843-3854`), and (2) `virtio-mem` `UNPLUG` and `UNPLUG_ALL` execute `discard_memory_range` before `handler.unmap` and do not roll back `blocks_state` or partial unmaps on error (`cloud-hypervisor/virtio-devices/src/mem.rs:516-604`).
- **Firecracker** takes the simplest conservative stance: legacy VFIO Type1 pins all DRAM identically, and both static config and hotplug hard-forbid combining VFIO with `balloon`, `virtio-mem`, or `virtio-pmem` (`firecracker/src/vmm/src/resources.rs:301-350`, `firecracker/docs/device-passthrough.md:267-298`).

One more cross-cutting DMA lesson from the survey concerns live upgrade: legacy VFIO's `VFIO_UPDATE_VADDR` allows updating `dma->vaddr` in a new process without checking that the new virtual address actually points to the same physical backing (`linux/include/uapi/linux/vfio.h:1648-1650`). The IOMMUFD VFIO compatibility layer explicitly rejects it (`linux/drivers/iommu/iommufd/vfio_compat.c:297-306`, commenting "It is hard to see how this could be implemented safely"). Native IOMMUFD solves this cleanly with `IOMMU_IOAS_MAP_FILE` + `IOMMU_IOAS_CHANGE_PROCESS` (`linux/include/uapi/linux/iommufd.h:251-276,1197-1216`), which pairs directly with our Q3 sealed-`memfd` decision.

Finally, `virtio-iommu` in Virtio 1.4 mirrors VFIO/IOMMUFD's mapping discipline: `MAP` creates non-overlapping closed intervals `[virt_start; virt_end]`, and `UNMAP` forbids partially bisecting an existing mapping (`specs-pdf-to-txt/virtio-v1.4-cs01.txt:14915-15063`). That isomorphism lets guest-driven vIOMMU entries project cleanly onto IOAS mappings without splitting.

## 4. What is decided vs what remains open

Based on `docs/scope.md` (0.3) and our M0 review:

- **Decided (scope & architecture):**
  - `VFIO + balloon` is statically mutually exclusive in the decision layer (pinned memory cannot be reclaimed by balloon or free page reporting).
  - `VFIO + virtio-mem` is supported by registering DMA mappings at pluggable block granularity (never as one monolithic mapping that cannot be bisected on unplug), respecting kernel DMA mapping limits.
  - Future VFIO support targets VFIO cdev + IOMMUFD (`IOMMU_IOAS_MAP_FILE` / `IOMMU_IOAS_CHANGE_PROCESS`), not legacy `VFIO_UPDATE_VADDR`.
- **Open (M2 decision gate & future probes):**
  - **`virtio-mem` unplug ordering ("discard then unmap" vs "unmap then discard"):** Our M0 survey revealed an explicit disagreement in existing codebases. Both QEMU (`qemu/hw/virtio/virtio-mem.c:473-484`) and Cloud Hypervisor (`cloud-hypervisor/virtio-devices/src/mem.rs:516-559`) call discard before VFIO DMA unmap, whereas kernel mm semantics point toward unmapping DMA before discarding so pages are actually freed on discard and rollback on unmap failure is simpler. Note that on unplug the guest has already released the block, so for a cooperative guest the transient split between discard and unmap is unobservable and the pinned page is freed once unmap completes; the trade-off concerns malicious guest DMA in the window, reclaim timing, and failure rollback. We intentionally left this choice open for testbed scenario S6.
  - **`virtio-iommu` + `virtio-mem` enforcement of I7:** Whether `virtio-mem` unplug should reject blocks that still have active guest vIOMMU mappings or revoke those mappings first (and how emulated devices drain in-flight `VolatileSlice`s before acknowledging `virtio-iommu` `UNMAP`) remains open.
  - **Unprobed items:** `FOLL_PIN | FOLL_LONGTERM` via `io_uring` registered buffers or VFIO hardware, and direct experimental comparison of both unplug orders with VFIO attached.

> **Update (2026-12-07):** Our finalized Q5 retire protocol ([Part 6: Publishing and reclaiming memory views](vmm-memory-6-publish-and-reclaim.md)) settles both open policy questions structurally: every retirement must revoke all external projections (including VFIO/IOMMUFD `UNMAP_DMA`) and drain leases before crossing the step-4 discard commit point ("unmap then discard"), and unplugging a `virtio-mem` block still mapped by `virtio-iommu` is rejected with `VIRTIO_MEM_RESP_BUSY` (decision D4). Direct empirical probes with real `FOLL_PIN | FOLL_LONGTERM` / VFIO hardware remain pending.

## Takeaways

- Linux `madvise` and `fallocate(PUNCH_HOLE)` do not block discarding DMA-pinned pages, and neither VFIO nor IOMMUFD registers an `mmu_notifier`.
- Our `vmsplice` probe (F8) confirmed on Linux 7.0 that punching a hole on a referenced `memfd` page silently splits the guest's fresh zero page from the reference holder's old page (`0x1111_1111`).
- Invariant I7 must be enforced in the VMM's decision and protocol layers: `VFIO + balloon` is mutually exclusive, and `VFIO + virtio-mem` requires block-granularity mappings because VFIO/IOMMUFD forbid bisecting unmaps.
- `virtio-mem` unplug order and `virtio-iommu` + `virtio-mem` pin coordination remain explicitly open pending S6 and M3 protocol specs.

## References

- Dragonball Evolved docs and code: `docs/scope.md` (0.3), `crates/vmm/src/memlab/s6_discard.rs`, `crates/memory/src/validate.rs`
- Linux & specs: `linux/Documentation/core-api/pin_user_pages.rst:207-209`, `linux/mm/madvise.c:875-901,1024-1068`, `linux/mm/memory.c:1643-1652`, `linux/mm/shmem.c:1359-1402`, `linux/mm/truncate.c:170-178`, `linux/fs/splice.c:1413`, `linux/io_uring/memmap.c:78`, `linux/drivers/vfio/vfio_iommu_type1.c:598,1474-1490,1592-1620`, `linux/include/uapi/linux/vfio.h:1648-1650,1679-1681`, `linux/drivers/iommu/iommufd/pages.c:797,939,947`, `linux/drivers/iommu/iommufd/vfio_compat.c:297-306`, `linux/include/uapi/linux/iommufd.h:251-276,316-319,1197-1216`, `specs-pdf-to-txt/virtio-v1.4-cs01.txt:14915-15063`
- Reference VMMs: `qemu/system/physmem.c:4392-4494`, `qemu/hw/vfio/listener.c:99-125,220-329`, `qemu/hw/virtio/virtio-mem.c:473-484`, `cloud-hypervisor/vmm/src/config.rs:3843-3854`, `cloud-hypervisor/virtio-devices/src/mem.rs:516-604`, `firecracker/src/vmm/src/resources.rs:301-350`, `firecracker/docs/device-passthrough.md:267-298`
