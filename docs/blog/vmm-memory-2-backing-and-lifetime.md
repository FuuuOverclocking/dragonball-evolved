# Backing guest RAM: sealed memfd, MAP_SHARED, and a VA reservation that lives as long as the VM

Series: [Index](README.md) | Previous: [Part 1: What a VMM memory subsystem actually has to do](vmm-memory-1-landscape.md) | Next: [Part 3: KVM memslots in practice](vmm-memory-3-kvm-memslots.md)

**TL;DR:** We decided to default guest RAM in Dragonball Evolved to sealed `memfd` (`F_SEAL_SHRINK`, `F_SEAL_GROW`, `F_SEAL_SEAL`) mapped with `MAP_SHARED`, because a single fd-backed shared design serves vhost-user, local hot upgrade, IOMMUFD `IOMMU_IOAS_MAP_FILE` / `IOMMU_IOAS_CHANGE_PROCESS`, and offset-matched snapshots without separate code paths. Combined with our working hypothesis H1 -- reserving a contiguous `PROT_NONE` virtual address range for the VM lifetime and reclaiming memory via page discard rather than `munmap` -- our KVM testbed confirms that `fallocate(PUNCH_HOLE + KEEP_SIZE)` and `madvise(MADV_REMOVE)` behave identically on mapped sealed `memfd`, while `madvise(MADV_DONTNEED)` frees nothing and leaves guest data intact.

## 1. Backing kinds and why we default to sealed memfd + MAP_SHARED

A VMM can back guest memory with anonymous private mappings, regular files, hugetlbfs files, `memfd`, or (for confidential computing) `guest_memfd`. Across the reference VMMs we surveyed in M0, every subsystem that crosses process or kernel-object boundaries converges on shared file-descriptor backings:

- **Cloud Hypervisor** splits RAM creation into four branches in `create_ram_region_raw` (`cloud-hypervisor/vmm/src/memory_manager.rs:2775-2815`): reused fd for local migration (`MAP_SHARED`), regular file (`MAP_SHARED` or `MAP_PRIVATE`), sealed `memfd` (`F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL`, `MAP_SHARED`) whenever `shared || hugepages` is requested without a file, and anonymous `MAP_PRIVATE` otherwise. `vhost-user`, `vfio-user`, and local `memory_mode=memfds` hot upgrade all require `file_offset().is_some()` and shared memory (`cloud-hypervisor/vmm/src/config.rs:3433-3448`, `cloud-hypervisor/vmm/src/lib.rs:3456-3462`).
- **Firecracker** supports anonymous memory, snapshot files, and a single sealed `MemfdBacking` whose internal byte layout matches the snapshot memory file offset-for-offset, allowing a UDS handover of `[uffd, memfd]` plus JSON `Vec<GuestRegionMapping>` (`firecracker/src/vmm/src/vstate/memory.rs:1040-1100`, `firecracker/src/vmm/src/mem_backend.rs:26-136`).
- **QEMU 11** prefers `memfd` for shared anonymous RAM in its CPR-transfer cross-process live upgrade path (`qemu/system/physmem.c:2439-2530`).
- **Linux 7.4 IOMMUFD** deliberately refuses to implement the legacy `VFIO_UPDATE_VADDR` ioctl (`linux/drivers/iommu/iommufd/vfio_compat.c:297-306`) and instead provides native fd-based DMA mapping and process handover: `IOMMU_IOAS_MAP_FILE` maps a `memfd` range without depending on a process virtual address, and `IOMMU_IOAS_CHANGE_PROCESS` atomically transfers pinned-page accounting to the new process (`linux/include/uapi/linux/iommufd.h:251-276,1197-1216`).

Those four lines of evidence led to our **Q3 decision**: guest RAM defaults to a sealed `memfd` (`F_SEAL_SHRINK`, `F_SEAL_GROW`, `F_SEAL_SEAL`) mapped with `MAP_SHARED`. Sealing against shrink and grow prevents an external process (such as a vhost-user backend) from truncating the backing and triggering `SIGBUS` in the VMM (`cloud-hypervisor/vmm/src/memory_manager.rs:2775-2815`), while deliberately omitting `F_SEAL_WRITE` and `F_SEAL_FUTURE_WRITE` so the VMM can still punch holes (`linux/mm/shmem.c:3933`).

Separating the **backing object** (fd, size, page-size property, mapping ownership) from **GPA placement** also matches how VMMs bridge architectural holes (mapping increasing file offsets of one backing across the 3 GiB-4 GiB MMIO hole or the AMD HyperTransport `1012 GiB..1 TiB` hole, `cloud-hypervisor/vmm/src/memory_manager.rs:2700-2866`) and how `virtio-mem` exposes blocks from a single large backing. At the same time, our model does not depend on aliasing one backing page at two GPAs, keeping it compatible with future `guest_memfd` support where overlapping bindings of the same `guest_memfd` offset across memslots are forbidden (`linux/Documentation/virt/kvm/api.rst:6372-6377,6503-6506`). Whether a non-default anonymous `MAP_PRIVATE` branch should remain optional is left for the model draft (M1).

## 2. Hypothesis H1: reserve the VA range, never munmap at runtime

Deleting a host mapping with `munmap` while device worker threads or async I/O operations might still hold pointers into it is the root cause of use-after-unmap bugs (invariant I3). Look at what production VMMs actually do when shrinking guest RAM:

- **Firecracker** never calls `munmap` on guest RAM at runtime; `RawGuestRegionMmap` owns the mapping until VM teardown (`firecracker/src/vmm/src/vstate/memory.rs:305-317`), and reclaim happens in place via `madvise` or `MAP_FIXED`.
- **Cloud Hypervisor** implements `GuestMemory::remove_region` (`cloud-hypervisor/vm-allocator/src/guest_memory.rs:499`), but a codebase-wide search in our survey confirmed zero production callers; RAM shrink via `virtio-mem` and `balloon` discards pages in place.
- **QEMU** reserves `max_length` virtual address space for resizeable `RAMBlock`s and `virtio-mem`, discarding blocks without `munmap` until device unrealize (`qemu/system/physmem.c:2018-2070`, `qemu/hw/virtio/virtio-mem.c:473-484`).

Our working **hypothesis H1** generalizes this pattern: reserve a contiguous `PROT_NONE` virtual address range up front with `MAP_PRIVATE | MAP_NORESERVE`, populate sub-ranges via `MAP_SHARED | MAP_FIXED`, keep that reservation alive for the lifetime of the VM, and reclaim physical pages exclusively through page discard plus KVM memslot updates.

Our research testbed (`crates/vmm/src/memlab/backing.rs`) exercises this exact structure directly:

```rust
// (simplified) crates/vmm/src/memlab/backing.rs
pub(super) struct Reservation {
    base: NonNull<u8>,
    len: usize,
}

impl Reservation {
    pub(super) fn new(len: usize) -> Self {
        let raw = unsafe {
            mmap_anonymous(
                null_mut(),
                len,
                ProtFlags::empty(),
                MapFlags::PRIVATE | MapFlags::NORESERVE,
            )
        }
        .unwrap();
        Self { base: NonNull::new(raw.cast::<u8>()).unwrap(), len }
    }

    pub(super) fn map_shared(
        &mut self,
        offset: usize,
        memfd: &SealedMemfd,
        file_offset: u64,
        len: usize,
    ) -> NonNull<u8> {
        // Alignment and bounds assertions omitted
        let target = unsafe { self.base.as_ptr().add(offset) };
        let mapped = unsafe {
            mmap(
                target.cast(),
                len,
                ProtFlags::READ | ProtFlags::WRITE,
                MapFlags::SHARED | MapFlags::FIXED,
                memfd.fd(),
                file_offset,
            )
        }
        .unwrap();
        NonNull::new(mapped.cast::<u8>()).unwrap()
    }
}
```

Notice what `Reservation` omits: there is no runtime `unmap` method. The entire reservation is released once in `Drop`, after the `KvmVm` field declared ahead of it has already been dropped.

H1 is still a **hypothesis**, not a blanket cure-all. Our M0 survey already flagged its limits: H1 alone does not cover dynamic RAM addition whose upper bound is unknown at boot (such as unbounded ACPI DIMM hotplug) or hot-unplugged device memory (`virtio-pmem`, VFIO BARs) that QEMU, Cloud Hypervisor, and Firecracker do `munmap` at runtime (`qemu/hw/vfio/region.c:300-303`, `firecracker/src/vmm/src/vfio.rs:1255-1279`). Testing H1 against `Arc`-based reclaim for dynamic layouts is the job of upcoming scenario S3.

## 3. What we measured on Linux 7.0

To verify that this sealed-`memfd` + `Reservation` foundation behaves as Linux documentation claims under real KVM execution, we ran scenarios S1 and S6 (partial) in `crates/vmm/src/memlab/`.

**Host environment for all measurements in this post:** Linux `7.0.0-44-generic` (`CONFIG_HZ=1000`), `Intel(R) Xeon(R) 6982P-C`, `/sys/kernel/mm/transparent_hugepage/shmem_enabled = never` (4 KiB shmem pages), in-kernel KVM irqchip.

### Finding F1: straddling memslots, reversed file offsets, and hole MMIO

In `s1_straddling_slot_load_and_hole_mmio` (`crates/vmm/src/memlab/s1_static_layout.rs`), we backed an 8 MiB `PROT_NONE` reservation (`VA = base + GPA`) with an 8 MiB sealed `memfd`:

- Slot 0: GPA `0x0..0x10_0000` -> `memfd` offset `0x0` (32-bit guest code).
- Hole: GPA `0x10_0000..0x20_0000` (no memslot; stays `PROT_NONE`).
- Slot 1: GPA `0x20_0000..0x30_0000` -> `memfd` offset `0x50_0000`.
- Slot 2: GPA `0x30_0000..0x40_0000` -> `memfd` offset `0x20_0000` (adjacent in GPA, non-adjacent and reversed in the file).

The guest executed an unaligned 32-bit load at GPA `0x2f_fffe` straddling the slot 1 / slot 2 boundary and read the expected stitched value `0x6655_4433`. A guest store of `0xcafe_f00d` to GPA `0x30_0004` appeared at `memfd` offset `0x20_0004` when checked directly via `pread`. Reads and writes inside the unmapped hole (`0x18_0000` and `0x18_0010`) trapped cleanly as 4-byte `MmioRead` and `MmioWrite`.

### Findings F6 and F7: discard semantics on a mapped sealed memfd

In `crates/vmm/src/memlab/s6_discard.rs`, we mapped a 4 MiB sealed `memfd` with `MAP_SHARED` into a live KVM memslot and used our deterministic guest interpreter (`Interp`) to write `0x1111_1111` to page `X` (GPA `0x20_0000`) and `0x2222_2222` to adjacent page `Y` (GPA `0x20_1000`). Before discarding, `fstat(memfd).st_blocks * 512` reported `12288` bytes (three 4 KiB pages: code + X + Y). We then compared three Linux discard calls without removing the memslot or unmapping the VA:

| Probe | Operation on page X | `allocated_bytes` before / after | `pread(X)` | Guest `read(X)` | Guest `read(Y)` | Host mapped `read_u32(X)` | `mmio_exits` |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| `s6_punch_hole_on_mapped_memfd_reads_zero` | `fallocate(PUNCH_HOLE + KEEP_SIZE)` | 12288 / 8192 | `0` | `0` | `0x2222_2222` | `0` | 0 |
| `s6_madv_remove_matches_punch_hole` | `madvise(MADV_REMOVE)` | 12288 / 8192 | `0` | `0` | `0x2222_2222` | `0` | 0 |
| `s6_madv_dontneed_on_shared_memfd_keeps_contents` | `madvise(MADV_DONTNEED)` | 12288 / 12288 | `0x1111_1111` | `0x1111_1111` | `0x2222_2222` | - | 0 |

In the `punch_hole` probe, writing `0x3333_3333` back to page `X` afterwards re-allocated the page normally and was observed via `pread(0x20_0000) == 0x3333_3333`.

The contrast between F6 and F7 is sharp:

- **F6 (measured):** On a `MAP_SHARED` sealed `memfd` (without `F_SEAL_WRITE`), `fallocate(PUNCH_HOLE + KEEP_SIZE)` and `madvise(MADV_REMOVE)` are equivalent. Both immediately free the 4 KiB shmem page (`12288 -> 8192`), synchronize EPT via KVM's `mmu_notifier` (`linux/Documentation/virt/kvm/api.rst:1414-1417`) so the guest sees zeros without any MMIO exit, leave adjacent page `Y` untouched, and allow subsequent writes to fault in fresh pages.
- **F7 (measured):** `madvise(MADV_DONTNEED)` on a `MAP_SHARED` `memfd` frees zero bytes (`12288 -> 12288`) and leaves the old contents intact for both guest and host. Code paths for `balloon` and `virtio-mem` on `memfd` backings must use `PUNCH_HOLE` or `MADV_REMOVE`, never `MADV_DONTNEED`.

## 4. Pitfalls from the survey

Our survey uncovered four backing-and-discard pitfalls in existing VMMs that directly shape our design constraints:

1. **`mprotect(PROT_NONE)` breaks local fault isolation.** Firecracker protects unplugged `virtio-mem` slots by calling `mprotect(PROT_NONE)` while keeping the VA range allocated (`firecracker/src/vmm/src/vstate/memory.rs:689-731`). If a malicious guest submits a virtio descriptor pointing into an unplugged slot, a host dereference raises `SIGSEGV` and terminates the VMM process (`firecracker/docs/memory-hotplug.md:291-295,340-346`), and `mprotect` offers no protection to external vhost-user processes. We want access checks to return an error instead of killing the VMM.
2. **`fallocate(PUNCH_HOLE)` on a `MAP_PRIVATE` file corrupts shared sources.** QEMU's `ram_block_discard_shared_range` calls `fallocate(PUNCH_HOLE)` on file-backed private mappings, which punches holes in the underlying file and corrupts other mappings sharing that source (`qemu/system/physmem.c:4194-4210`).
3. **In-place `MAP_FIXED` anonymous replacement hits `max_map_count`.** Firecracker's workaround for discarding pages from a `MAP_PRIVATE` snapshot file is `mmap(MAP_FIXED | MAP_ANONYMOUS | MAP_PRIVATE | MAP_NORESERVE)` (`firecracker/src/vmm/src/vstate/memory.rs:801-858`). Roughly 32K scattered 4 KiB discards split the VMA table past Linux's default `65530` limit, at which point failure forces `panic!` because the previous mapping has already been torn down (`firecracker/docs/ballooning.md:520-530`).
4. **Hugepages + VFIO + `MAP_PRIVATE` trigger copy-on-write.** Cloud Hypervisor forces `MAP_SHARED` whenever `hugepages` is enabled specifically to avoid CoW interactions with VFIO page pinning (issue #4805, `cloud-hypervisor/vmm/src/memory_manager.rs:2803-2807`).

## 5. Never hardcode the host page size

While writing our testbed (`crates/vmm/src/memlab/backing.rs`), we used a test-only constant `PAGE_SIZE = 0x1000` with an explicit comment warning that it is a test shortcut. In production code, page sizes are not a single compile-time constant -- there are three distinct granularities (Q3):

- **Host base page size**, obtained at runtime (for example via `sysconf(_SC_PAGESIZE)`), which governs `mmap`, `madvise`, and dirty-bitmap granularity.
- **Backing page size**, recorded as a property of each backing object (for example 2 MiB or 1 GiB for hugetlbfs), which determines discard rounding (`balloon` must sort, merge, and discard only full host/backing pages, `cloud-hypervisor/virtio-devices/src/balloon.rs:285-493`) and alignment.
- **Guest architectural page granularity**, expressed as a named constant under `arch/`.

Keeping these three separate from the start avoids silent bugs when moving from 4 KiB shmem to hugetlbfs or non-4 KiB host kernels.

## Takeaways

- Defaulting guest RAM to sealed `memfd` (`F_SEAL_SHRINK`, `F_SEAL_GROW`, `F_SEAL_SEAL`) with `MAP_SHARED` unifies vhost-user, local hot upgrade, IOMMUFD `MAP_FILE` / `CHANGE_PROCESS`, and offset-matched snapshots.
- On Linux 7.0 (`shmem_enabled = never`), `fallocate(PUNCH_HOLE + KEEP_SIZE)` and `madvise(MADV_REMOVE)` release shmem pages and zero guest views cleanly with zero MMIO exits (F6), whereas `madvise(MADV_DONTNEED)` is a no-op for content discard on `MAP_SHARED` `memfd` (F7).
- Hypothesis H1 (VM-lifetime VA reservation, zero runtime RAM `munmap`) eliminates user-space use-after-unmap for RAM shrink, but its interaction with dynamic region addition and device hot-unplug remains to be tested in S3.
- Production code must never hardcode `PAGE_SIZE = 0x1000`; host page size, backing page size, and guest architectural page size are three distinct quantities.

## References

- Dragonball Evolved code: `crates/vmm/src/memlab/backing.rs`, `crates/vmm/src/memlab/s1_static_layout.rs`, `crates/vmm/src/memlab/s6_discard.rs`, `crates/memory/src/{backing.rs,reservation.rs,host.rs}`
- QEMU 11.1.92: `qemu/system/physmem.c:2018-2070,2439-2530,4194-4210`, `qemu/hw/virtio/virtio-mem.c:473-484`, `qemu/hw/vfio/region.c:300-303`
- Cloud Hypervisor: `cloud-hypervisor/vmm/src/memory_manager.rs:2700-2866`, `cloud-hypervisor/vmm/src/config.rs:3433-3448`, `cloud-hypervisor/vmm/src/lib.rs:3456-3462`, `cloud-hypervisor/vm-allocator/src/guest_memory.rs:499`, `cloud-hypervisor/virtio-devices/src/balloon.rs:285-493`
- Firecracker: `firecracker/src/vmm/src/vstate/memory.rs:305-317,689-731,801-858,1040-1100`, `firecracker/src/vmm/src/mem_backend.rs:26-136`, `firecracker/src/vmm/src/vfio.rs:1255-1279`, `firecracker/docs/memory-hotplug.md:291-295,340-346`, `firecracker/docs/ballooning.md:520-530`
- Linux: `linux/Documentation/virt/kvm/api.rst:1414-1417,6372-6377,6503-6506`, `linux/mm/shmem.c:3933`, `linux/include/uapi/linux/iommufd.h:251-276,1197-1216`, `linux/drivers/iommu/iommufd/vfio_compat.c:297-306`
