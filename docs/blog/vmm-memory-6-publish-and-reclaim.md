# Publishing and reclaiming memory views: three problems, QSBR, and leases

Series: [Index](README.md) | Previous: [Part 5: Open problems](vmm-memory-5-open-problems.md) | Next: [Theme 2, Part 1: Designing a Rust VMM for verification](verified-memory-1-architecture.md)

**TL;DR:** Question Q5 ("how do concurrent readers see updated views and when is it safe to reclaim memory?") turned out to be three distinct problems -- publication (P1), mapping lifetime (P2), and a writer-awaitable drain barrier (P3) -- plus a separate class of long-lived readers. Reserving guest RAM virtual addresses for the VM's lifetime eliminates P2, as all four VMMs we surveyed confirm, but does **not** eliminate P3. We settle Q5 with a `(c) + (d)` design: VM-lifetime VA reservation with in-place hole punching for RAM, atomic immutable snapshots, lightweight QSBR for short critical sections, per-region/block leases for long-lived readers, a unified retire protocol across all projections, and a strict split between host safety and device-defined guest-visible semantics.

## 1. Splitting Q5 into P1, P2, P3, and long-lived readers

Early in our research, we treated Q5 as a single mechanism choice. Separating the failure modes exposes three independent sub-problems:

| Sub-problem | Question | Failure mode |
| :--- | :--- | :--- |
| **P1 Publication** | How do vCPUs, device workers, and external processes observe a layout or block-bitmap change? | Workers miss newly plugged RAM or mappings (functional bug). |
| **P2 Lifetime** | When can a host virtual address mapping be `munmap`ped? | Use-after-unmap: `SIGSEGV` or reading reused host pages (memory safety, invariant I3). |
| **P3 Barrier** | When does the writer know that **no reader or external projection can still use the old view**, so it can safely punch holes, unmap DMA, or acknowledge unplug to the guest? | Violates I4 / I7: acknowledging unplug while stale accesses are in flight, or discarding pages while DMA holds pins (F8 showed Linux mm will not block this). |

A fourth dimension cuts across P2 and P3: **long-lived readers**. Not every access to guest memory finishes in microseconds:

- **Virtqueue ring caches** hold mapping references for the lifetime of an active queue.
- **In-flight async I/O** (`io_uring` or blocking disk/network calls) hands guest buffers to the kernel; even if the upper-level future is cancelled, the buffer must stay valid until the kernel returns the CQE (`crosvm/cros_async/src/sys/linux/uring_executor.rs:302-326,410-416`).
- **Software IOMMU exports and long-term DMA pins** may stay mapped until the guest explicitly sends `UNMAP`.

Putting long-lived readers inside a global grace-period critical section lets one slow disk or wedged backend stall all memory reclaim across the VM. Short view lookups and long-lived buffer occupancy must be separated.

## 2. Why VM-lifetime VA reservation (d) removes P2 but not P3

Even when guest RAM reserves a `PROT_NONE` virtual address window for the entire VM lifetime and never calls `munmap` at runtime (eliminating P2 use-after-unmap by construction), P3 still bites. Take `virtio-mem` unplug:

1. A device worker loads the old view's plugged-block bitmap, verifies block `B` is plugged, and prepares to write into `B`.
2. Before the write lands, the control plane removes `B` from the bitmap and calls `fallocate(PUNCH_HOLE, KEEP_SIZE)` or `madvise(MADV_REMOVE)` to free `B`'s host pages.
3. The worker's write lands in `B`'s still-valid virtual address. By finding **F6**, writing into a punched `MAP_SHARED` `memfd` silently allocates fresh host pages.

Nothing crashes -- P2 was never violated -- yet a block already acknowledged as unplugged quietly consumes host memory again, and an uncooperative guest can trigger this window on purpose. Guarding I4 and I7 requires an explicit P3 barrier confirming that every reader using the old view has exited its critical section before the writer punches the hole.

## 3. Comparing candidates (a)-(d)

| Dimension | (a) Quiesce (stop-the-world) | (b) `Arc` + atomic swap | (c) QEMU-style RCU + refcounts | (d) VM-lifetime VA |
| :--- | :--- | :--- | :--- | :--- |
| P1 Publication | Mutate while paused | `ArcSwap::store` | `rcu_set` + sync listeners | View unchanged; update bitmap |
| P2 Lifetime | Safe while paused | `munmap` on last `Arc` drop | Grace period + owner refcount | Eliminated by construction |
| P3 Barrier | Yes (global pause) | **No** (`ArcSwap::store` does not wait; raw HVA escapes `Arc`) | Yes (grace period) | **No** (must add separately) |
| Reader hot path | Zero | Atomic ops (`arc-swap` debt slots) | Enter/exit CS (near-zero with QSBR) | Zero (plus bitmap check) |
| Long-lived readers | Must drain all I/O to pause | Hold `Arc` | Explicit refcount / lease outside CS | Still tracked for P3 |
| Writer latency | Unbounded under slow I/O | Immediate | One grace period (non-blocking if async) | Immediate |

Two negative findings narrowed the field quickly:

- **`(b)` is RCU without a barrier.** `ArcSwap::store` pays active debt slots into strong `Arc` counts and returns immediately without waiting for old readers to drain (`arc-swap-1.9.3/src/debt/mod.rs:81-114`, `vm-memory-0.18.0/src/atomic.rs:145-147`). Cloning `Arc` on every access to poll `strong_count == 1` collapses under multi-core cache-line contention (Section 6).
- **`crossbeam-epoch` does not solve P3 either.** It is a lazy P2 garbage collector that defers destructors until bags fill; it offers no writer-awaitable completion barrier saying "all old readers have left the old epoch."

Only `(a)` and `(c)` provide a P3 barrier. `(a)` stalls the whole VM under slow I/O and violates fault isolation, so combining `(c)` with `(d)` gives us `(d)`'s zero runtime RAM `munmap` together with `(c)`'s complete P3 barrier.

## 4. What four production VMMs do (including crosvm)

After our M0 survey of QEMU, Cloud Hypervisor, and Firecracker, we added a focused Q5 survey of crosvm (`.references/crosvm` commit `9596d8cb7`). Across all four VMMs:

- **4/4 avoid runtime `munmap` on shrinking guest RAM.** QEMU reserves `max_length` VA for `RAM_RESIZEABLE` and `virtio-mem` (`qemu/system/physmem.c:2018-2070`, `qemu/hw/virtio/virtio-mem.c:473-484`); Cloud Hypervisor never calls `remove_region` in production; Firecracker freezes `GuestMemoryMmap` after boot; crosvm keeps `GuestMemory { regions: Arc<[MemoryRegion]> }` immutable for the whole VM lifetime with no RAM hotplug or `virtio-mem` (`crosvm/vm_memory/src/guest_memory.rs:288-292`).
- **Only QEMU has a general P3 mechanism** (RCU grace period + `mr->owner` + `MemoryListener` notifications, `qemu/system/memory.c:293-321,1085-1175`), though bundled with process-wide urcu, BQL, and `FlatView` flattening that we do not want.
- **crosvm illustrates the cost of ad-hoc barriers.** Dynamic device memory stays out of `GuestMemory` in main-process `KvmVm::mem_regions: Mutex<BTreeMap<MemSlot, Box<dyn MappedRegion>>>` (`crosvm/hypervisor/src/kvm/mod.rs:322-332,857-879`), cleanly encoding P2 via ownership and field drop order (`vm` dropped before `mem_regions`). For P3, however, crosvm built **four separate specialized barriers**:
  1. `vmm-swap` falls back to stop-the-world `(a)` via `VcpuSuspendGuard` + `SIGSTOP` (`crosvm/swap/src/processes.rs:45-74`).
  2. CoIOMMU + `virtio-balloon` adds synchronous `UnpinRequest` / CAS handshakes (`crosvm/devices/src/pci/coiommu.rs:487-536`).
  3. Software `virtio-iommu` export uses bidirectional eventfds awaiting `fault_resolved_event` (`crosvm/devices/src/virtio/iommu.rs:625-635`, currently unused and vulnerable to hanging the whole queue if one client crashes).
  4. Cross-process dynamic mappings use synchronous `Tube` / `SHMEM_UNMAP + REPLY_ACK`.

  That fragmentation leaves composition gaps: `NoIommu` VFIO + balloon is not blocked, and `VfioDmabufUnmap` drops dmabuf mappings without checking or calling `vfio_dma_unmap` (`crosvm/devices/src/virtio/iommu/sys/linux.rs:105-120`). At the same time, crosvm gave us a pattern worth keeping: `UringReactor` intentionally retains `OpData._mem` across `cancel_operation` until the kernel delivers the CQE (`crosvm/cros_async/src/sys/linux/uring_executor.rs:302-326,410-416`).

## 5. Our design: (c) + (d), QSBR, leases, and a unified retire protocol

Our finalized Q5 architecture (`docs/specs/q5/`, `crates/memory`) combines six pieces:

1. **RAM uses (d):** reserve a `PROT_NONE` VA window for the VM's lifetime, populate via sealed `memfd` (`MAP_SHARED + MAP_FIXED`), and reclaim strictly with `fallocate(PUNCH_HOLE, KEEP_SIZE)` or `madvise(MADV_REMOVE)` -- never `MADV_DONTNEED` (F7). Runtime `munmap` is disallowed for all RAM, including any future hot-unplugged DIMMs (D6), and reserved strictly for departing device mappings (`virtio-pmem`, VFIO BAR mmap).
2. **Atomic immutable snapshots:** `vmm-main` holds exclusive write ownership and publishes immutable view snapshots containing **both** the region table and the `virtio-mem` plugged-block bitmap.
3. **Lightweight QSBR for short critical sections (D1):** in-process device workers register as participants, and `vmm-main` registers only to go briefly online within scoped accesses to guest memory (staying **offline** by default and before returning to its top-level event loop or polling grace). Baseline vCPU threads do **not** register: slow-path device emulation runs on `vmm-main`, so vCPU threads never dereference guest HVAs, while guest RAM accesses are protected by KVM memslots and kernel SRCU. Workers mark themselves **offline** while blocked on `epoll` or `io_uring` or while parked, so idle threads never delay a grace period. Coming back online automatically loads the latest view version, and online threads report a quiescent state at loop boundaries. **Hard rule:** no thread may hold a QSBR critical section across a blocking syscall or `.await`; violating this triggers watchdog diagnostics rather than silent hangs.
4. **Fine-grained leases for long-lived readers:** in-flight async I/O (kept until CQE even on cancel), virtqueue ring caches, and future software IOMMU exports acquire a reference-counted lease on the **target region or block** while inside a short critical section, then release the critical section. One slow device can only stall retirement of its own block, never the whole VM.
5. **Composable projection revocation:** every derived view exposes a uniform revocation operation and completion signal:

| Projection | Revocation operation | Completion signal |
| :--- | :--- | :--- |
| KVM | `delete_memslot` | Sync ioctl return (kernel SRCU complete) |
| VFIO / IOMMUFD | `UNMAP_DMA` | Sync return |
| vhost-user | `REM_MEM_REG` | Backend `REPLY_ACK` (D5) |
| In-process workers / vCPU slow path | Publish view excluding range | QSBR grace period complete |
| Long-lived readers | Stop new leases (invisible in new view) | Target region/block lease count reaches zero |

6. **Unified 5-step retire state machine (asynchronous writer, D3):** `vmm-main` never blocks on a synchronous `synchronize` call. Any retirement enters `Retiring`, dispatches projection revocations and a grace period asynchronously, and crosses the irreversible **commit point** (step 4: punch hole or `munmap`) only when **all projections revoked AND grace period passed AND leases drained**. Before step 4, any timeout or failure rolls back cleanly (`Retiring -> Published`, e.g., replying `VIRTIO_MEM_RESP_BUSY`).

```mermaid
stateDiagram-v2
    [*] --> Published
    Published --> Retiring : publish_without_range
    Retiring --> Published : rollback
    Retiring --> Quiesced : all_barriers_met
    Quiesced --> Discarded : discard_commit
    Discarded --> [*]
```

## 6. Measuring the protocol in S3 (F9-F12)

We prototyped QSBR and ran four scenarios (`crates/vmm/src/memlab/s3_reclaim.rs`, release build, 3 independent runs on our 192-core Xeon running Linux `7.0.0-44-generic`, findings F9-F12):

- **S3a -- reproducing the P3 TOCTOU window (F9):** 4 short-reader workers checking `View { plugged }` with a 2 us (`delay_ns = 2000`) gap before writing, against 500 unplug + `punch_hole` rounds per run. `no_barrier` silently reallocated punched pages in `3 / 2 / 1` rounds (**`6/1500`** total); `qsbr` recorded **`0/3000`** across `delay_ns = 0` and `2000`.
- **S3b -- offline long-lived I/O breaks QSBR alone (F10):** adding one async I/O thread that takes a lease, goes offline, sleeps 100 us, and writes caused `qsbr_only` to reallocate in **`600/600`** rounds (100%). Waiting for leases (`qsbr_lease`) brought reallocations to **`0/600`**.
- **S3c -- reader hot-path overhead and writer latency (F11):** across `W in {1, 4, 16}` workers with a writer publishing every 1 ms:
  - `static` borrow: `0.19 ns/iter`.
  - `qsbr` (even with `SeqCst` `quiescent()` on every single-word write): flat **`8.08-8.14 ns/iter`** at 1, 4, and 16 workers, with writer barrier median `0.4-2.0 us` (p99 `1.1-12.8 us`).
  - `arc_swap_load`: `13.41-13.45 ns/iter`, but provides no P3 barrier.
  - `arc_clone` (`load_full()` + polling `strong_count == 1`): degraded from `20.90-21.87 ns/iter` (1 worker) to `354.53-414.96 ns/iter` (4 workers) to **`1765.95-1929.26 ns/iter`** (16 workers) -- roughly 90x slower from contention and ~220x slower than `qsbr`.
- **S3d -- stuck readers and offline isolation (F12):** an offline reader sleeping 200 ms yielded a **`0.000 ms`** grace period (`lagging = []`); a reader violating the rule by sleeping 200 ms inside its critical section was flagged at the 50 ms watchdog with `lagging = [0]` (`200.05 ms` total).

## 7. Layering correctness: host safety vs guest-visible semantics

Finding F3 (`600/600` transition holes when replacing a live memslot) forced a second realization: we do not need a single global backing-replacement policy. Most operations never replace a guest-accessible backing at all:

| Operation | Replaces live backing? | Notes |
| :--- | :--- | :--- |
| `virtio-mem` plug/unplug, `virtio-balloon` | No | In-place hole punch on existing memslot (F6) |
| ACPI DIMM hot-add, `virtio-mem` dynamic slot enable | No | Adds a new slot without touching existing ranges |
| DIMM unplug, `virtio-mem` full-slot disable | No | Slot deleted only after guest agreement (`_EJ0` / all blocks unplugged) |
| VFIO BAR relocation | No (moves GPA) | Guest writes BAR; MMIO exit during move matches PCIe undecoded semantics (Q2) |
| `KVM_MEM_READONLY` flip | Delete + create | Typical source is pflash romd, excluded by Q2 |
| Device shared-memory windows (`virtiofs` DAX, `virtio-gpu` blob, `SHMEM_MAP`) | **Yes** | Dynamic files/dmabufs mapped into a live BAR window; all outside baseline |

So we split correctness into two layers (decision **D2**):

- **Host safety layer (device-independent, holds even for a hostile guest):** R1, I3, I7, no cross-file exposure to in-process readers, and guest violations confined to the offending VM -- enforced uniformly by the retire protocol.
- **Guest-visible semantics layer (declared per device):** devices submit a pure-data `RetireRequest { range, trigger, on_violation }`. The memory layer chooses KVM revocation purely from `on_violation`:
  - `Trap` (delete memslot -> MMIO exit): **baseline choice** (PCI undecoded access, DIMM / `virtio-mem` slot disable).
  - `ReadZero` (keep memslot, overlay with `MAP_FIXED`): **deferred** until DAX / GPU blob / `SHMEM_MAP` enter scope, because three prerequisites remain: guest writes to a read-only anonymous overlay make `KVM_RUN` return `-EFAULT` (`linux/arch/x86/kvm/mmu/mmu.c:3640-3641`), VMA splitting risks hitting `max_map_count`, and other projections + in-process readers still need full retire.
  - `Atomic` (briefly inhibit vCPUs): not needed in baseline.

## 8. Finalized Q5 decisions (D1-D6)

| ID | Decision | Final choice (2026-12-06) |
| :--- | :--- | :--- |
| **D1** | Grace-period mechanism | Self-implemented lightweight QSBR (online/offline states) + fine-grained leases |
| **D2** | Backing replacement over live GPA | Layered correctness: devices declare `on_violation`; baseline needs only `Trap`, `ReadZero` deferred |
| **D3** | Writer waiting mode | Asynchronous notification (`Retiring` state driven by facts on single-threaded `vmm-main`) |
| **D4** | `virtio-mem` unplug while vIOMMU maps block | Reject and reply `VIRTIO_MEM_RESP_BUSY` (clean rollback before commit point) |
| **D5** | External `vhost-user` trust boundary | Treat `REM_MEM_REG` + `REPLY_ACK` as revocation completion; backend violations affect only its own VM |
| **D6** | Runtime `munmap` of RAM (including DIMMs) | Disallowed for all RAM (reserve VA, delete memslot + punch hole); `munmap` reserved for independent device mappings |

With the design and empirical probes settled, Theme 2 turns to how we specify, model-check, and structure this architecture in Rust -- including the TLA+ verification of Q5 in [Theme 2, Part 4](verified-memory-4-model-checking-reclaim.md).

## Takeaways

- Q5 is three distinct problems (P1 publication, P2 lifetime, P3 barrier) plus long-lived readers; VM-lifetime VA reservation removes P2 for RAM but leaves P3 intact.
- All four VMMs we surveyed avoid runtime RAM `munmap`, while crosvm's four disjoint P3 barriers demonstrate why a single composable retire protocol avoids cross-feature gaps.
- S3 measurements confirm both failure windows (`6/1500` without a barrier, `600/600` without leases) and show flat `8.08-8.14 ns/iter` QSBR reader latency vs `1765.95-1929.26 ns/iter` `arc_clone` contention at 16 workers.
- Splitting host safety from device-declared `on_violation` keeps baseline KVM revocation simple (`Trap`) while accommodating future shared-memory windows cleanly.

## References

- Dragonball Evolved specs and code: `docs/specs/q5/{Q5Retire.tla,README.md}`, `crates/memory/src/{retire.rs,qsbr.rs,lease.rs,view.rs}`, `crates/vmm/src/memlab/{qsbr.rs,s3_reclaim.rs}`
- Reference VMMs: `qemu/system/physmem.c:2018-2070`, `qemu/system/memory.c:293-321,1085-1175`, `qemu/hw/virtio/virtio-mem.c:473-484`, `crosvm/vm_memory/src/guest_memory.rs:288-292`, `crosvm/hypervisor/src/kvm/mod.rs:322-332,857-879`, `crosvm/devices/src/pci/coiommu.rs:487-536`, `crosvm/devices/src/virtio/iommu.rs:625-635`, `crosvm/devices/src/virtio/iommu/sys/linux.rs:105-120`, `crosvm/swap/src/processes.rs:45-74`, `crosvm/cros_async/src/sys/linux/uring_executor.rs:302-326,410-416`
- `vm-memory`, `arc-swap`, and Linux: `arc-swap-1.9.3/src/debt/mod.rs:81-114`, `vm-memory-0.18.0/src/atomic.rs:145-147`, `linux/arch/x86/kvm/mmu/mmu.c:3640-3641`
