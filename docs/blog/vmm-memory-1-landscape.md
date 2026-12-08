# What a VMM memory subsystem actually has to do

Series: [Index](README.md) | Next: [Part 2: Backing guest RAM](vmm-memory-2-backing-and-lifetime.md)

**TL;DR:** A modern VMM's memory subsystem is not a static array of host pointers; it is a single logical source of truth that must be projected consistently into KVM memslots, VMM device access views, vhost-user tables, DMA/IOMMU mappings, and snapshot streams while an untrusted guest mutates memory and asynchronously negotiates hotplug, unplug, and PCI BAR relocation. After surveying QEMU, Cloud Hypervisor, Firecracker, `vm-memory`, and PCIe/Virtio/ACPI/Linux sources, we decided to reject priority-based address overlapping altogether: host-placed regions are non-overlapping by construction, and guest-placed BARs are decoded by a pure function using host-bridge window bounds plus symmetric conflict exclusion.

## 1. One fact, many views

At first glance, guest RAM looks simple: allocate host memory, hand a pointer to KVM, and let vCPUs execute. Once a VMM supports virtio devices, hotplug, device passthrough, and live migration or snapshots, that single guest physical address (GPA) space turns into at least five distinct views that must agree with one another:

1. **The KVM memslot table** (`kvm->memslots[as_id]`, `linux/virt/kvm/kvm_main.c:729-777`), which tells the hypervisor how GPA ranges map to host virtual addresses (HVAs) and carries per-slot flags such as read-only or dirty logging.
2. **The VMM and device worker access view**, used by emulated devices and virtqueue workers to read descriptors and read or write guest buffers without invoking Rust aliasing undefined behavior.
3. **DMA and IOMMU mappings** (`vfio_dma` or `IOMMUFD_OBJ_IOAS`, `linux/Documentation/userspace-api/iommufd.rst:35-65`), which pin guest pages in the host kernel and program hardware IOMMU page tables for passthrough devices.
4. **vhost-user shared memory regions**, passed as `(fd, offset, gpa, len)` descriptors to external device processes.
5. **The snapshot and export view**, which serializes both the layout metadata and the populated backing pages for save/restore, precopy migration, or local process handover.

Linux KVM and VFIO/IOMMUFD do not know about each other and manage completely independent lifecycles (`linux/virt/kvm/kvm_main.c:729-777`, `linux/Documentation/userspace-api/iommufd.rst:35-65`). Keeping all views consistent is entirely the VMM's job.

Not every view is a pure projection of the guest physical memory map, either. Across the VMMs we surveyed, KVM memslots, VMM worker views, vhost-user tables, and non-vIOMMU VFIO mappings can all be modeled as projections of a single primary graph combined with a populated-block mask (for partially plugged `virtio-mem` regions). By contrast, when a virtual IOMMU (`virtio-iommu`) is present, its IOVA-to-GPA mapping table is driven directly by the guest and carries independent state that must be snapshotted on its own (`qemu/hw/vfio/listener.c:524-620`, `qemu/hw/virtio/virtio-iommu.c:407-472`). Keeping vIOMMU mappings outside the primary memory graph is one of our working hypotheses (H5).

```mermaid
flowchart LR
    Graph["Primary Memory Graph (GPA placements + attributes + populated blocks)"]
    Backing["Host Backings (fd, offset, mapping ownership)"]
    Kvm["KVM Memslots (projection)"]
    Worker["VMM / Device Access View (projection)"]
    Vhost["vhost-user Regions (projection)"]
    VfioId["VFIO DMA without vIOMMU (projection)"]
    Snap["Snapshot / Export (backings + populated mask)"]
    Viommu["virtio-iommu State (guest-driven, independent)"]
    VfioIommu["VFIO DMA with vIOMMU"]

    Graph --> Kvm
    Graph --> Worker
    Graph --> Vhost
    Graph --> VfioId
    Graph --> Snap
    Backing --> Kvm
    Backing --> Worker
    Backing --> Vhost
    Backing --> Snap
    Viommu --> VfioIommu
```

One boundary question we settled early (for now) is how to treat host-backed device memory such as `virtio-pmem`. Both Cloud Hypervisor (`cloud-hypervisor/virtio-devices/src/pmem.rs:268`) and Firecracker (`firecracker/src/vmm/src/vstate/vm.rs:84`, `firecracker/src/vmm/src/devices/virtio/pmem/device.rs:288-290`) keep `virtio-pmem` and VFIO BARs on the device object outside `GuestMemory`. In Dragonball Evolved, we **decided** to start by including `virtio-pmem` in the primary memory graph so it shares placement records, non-overlap checks, and KVM memslot projection, while testing its effect on DMA views, vhost-user, and reclaim in a dedicated testbed scenario (S9). If that coupling proves harmful, we will split it out.

## 2. Dynamic operations and an untrusted guest

Our baseline implementation scope (`docs/scope.md`) is intentionally small: x86-64, KVM, PVH direct kernel boot, virtio-pci `blk` and `console`, local snapshot/restore, and seccomp. Even so, our design constraints forbid designing the memory model around a static VM. From day one, the model must accommodate six kinds of memory-state changes:

- **Boot layout**: initial RAM, firmware, and fixed MMIO holes, built without guest handshaking.
- **ACPI DIMM hotplug** (`PNP0C80`): host-initiated addition (and in ACPI 6.5, ejection) of memory devices.
- **`virtio-mem` block plug and unplug**: host sets `requested_size`, guest asynchronously sends `PLUG`, `UNPLUG`, `UNPLUG_ALL`, and `STATE` requests.
- **`virtio-balloon`**: inflate/deflate, free page reporting, and free page hinting, reclaiming host pages without changing KVM memslots.
- **`virtio-pmem`**: persistent file-backed memory exposed to the guest with asynchronous `FLUSH` requests (`specs-pdf-to-txt/virtio-v1.4-cs01.txt:17297-17365`).
- **Host-backed PCI BARs** (such as VFIO BAR mmaps): mapped at device creation, relocated whenever the guest reprograms PCI configuration space, and unmapped on hot-unplug.

Two realities govern all six operations:

First, **the guest is an untrusted concurrent writer**. While the VMM reads virtqueue descriptors, snapshots dirty pages, or reprograms mappings, vCPUs may be mutating any writable guest page concurrently, or submitting descriptors pointing to unmapped or unplugged GPAs. Local fault isolation matters: a misbehaving guest must produce an error on that device path, not crash the VMM process.

Second, **any operation that depends on guest cooperation may stall forever or complete only partially**:

- In Linux ACPI memory hotplug, a guest booted with `acpi_no_memhotplug` ignores notifications (`linux/drivers/acpi/acpi_memhotplug.c:341-354`), and partial additions have no rollback (`linux/drivers/acpi/acpi_memhotplug.c:200-202`). On hot-remove, if pages cannot be offlined, Linux reports failure via `_OST` and never calls `_EJ0` (`linux/drivers/acpi/scan.c:548-557`). ACPI 6.5 explicitly forbids relying on `_OST` for correctness; `_EJ0` is the sole safe synchronization point to tear down mappings (`specs/acpi-6.5/source/06_Device_Configuration.rst:3944-3956,4376`).
- In Virtio 1.4, a `virtio-mem` driver is explicitly permitted never to reach `requested_size` (`specs-pdf-to-txt/virtio-v1.4-cs01.txt:16397-16399`). When Linux hits `-EBUSY` or receives `VIRTIO_MEM_RESP_BUSY` (for instance during migration freeze), it backs off exponentially and retries indefinitely; if the host replies `VIRTIO_MEM_RESP_ERROR`, the driver marks the device permanently `broken` (`linux/drivers/virtio/virtio_mem.c:2476-2512`). Device reset must also preserve plugged block state and contents (`specs-pdf-to-txt/virtio-v1.4-cs01.txt:16288,16317-16319`).
- In `virtio-balloon`, Linux retries failed page allocations after a 200 ms sleep (`linux/drivers/virtio/virtio_balloon.c:257-266,580-590`) and may never converge. Furthermore, without `VIRTIO_BALLOON_F_MUST_TELL_HOST` or under free page reporting, the device may only discard pages before returning the ack (`specs-pdf-to-txt/virtio-v1.4-cs01.txt:10228-10229,10482-10484`), and if `VIRTIO_BALLOON_F_PAGE_POISON` is negotiated with a non-zero `poison_val`, simply zeroing pages is forbidden (`specs-pdf-to-txt/virtio-v1.4-cs01.txt:10490-10491`).

The architectural consequence is clear: guest-cooperative shrink or hotplug cannot be synchronous transactions that block the VMM control plane or freeze pause/snapshot transitions. They must be modeled as asynchronous protocols separating desired state from guest-confirmed state.

## 3. Three reference designs

Before writing our own model, we surveyed three production VMMs in `.references/` -- QEMU 11.1.92, Cloud Hypervisor, and Firecracker -- alongside `vm-memory 0.18`. Each occupies a different point in the complexity-versus-flexibility trade-off:

| Aspect | QEMU 11.1.92 | Cloud Hypervisor | Firecracker |
| :--- | :--- | :--- | :--- |
| Source of truth | Dual: `MemoryRegion` DAG + global `RAMList` indexed by `ram_addr_t` | `MemoryManager` + zones (`GuestMemory`); device BAR/pmem held on devices | Immutable `GuestMemoryMmap` built at boot/restore; device BAR/pmem separate |
| Address overlaps | Priority tree flattened into `FlatView`; later insertion wins at equal priority | No priority overlap; allocators isolate windows; BAR move rejects conflicts | No priority overlap; static `ResourceAllocator`; single-BAR relocation |
| View publication & reclaim | BQL writes, RCU reads of `FlatView`, QOM owner refcounts, `accel_ioctl_inhibit` | `GuestMemoryAtomic` (`ArcSwap`), production code never removes RAM regions | VA lives as long as VM (zero runtime RAM `munmap`); `PROT_NONE` for unplugged slots |
| `virtio-mem` slots | 1 slot by default, optional `dynamic-memslots` (`>= 1 GiB` aliases) | Single large KVM memslot for whole region; 2 MiB block DMA handlers | Split evenly into coarse slots (default 128 MiB, `64 * page_size` aligned) |
| Restore & slot IDs | Recomputed dynamically by scanning free array slots; aborts if exhausted | Records slot IDs in state, but restore increments `next_memory_slot` and leaks old IDs | Pure `validate_layout` check on restore; slot IDs recomputed, not persisted |

A few specific code-level lessons stood out from this survey:

- **QEMU** handles every legacy x86 feature and passthrough quirk through its declarative `MemoryRegion` DAG (`qemu/include/system/memory.h:560-609`), flattened into `FlatView` (`qemu/system/memory.c:638-687`) and distributed to KVM, VFIO, and vhost via `MemoryListener` callbacks (`qemu/system/memory.c:1085-1175`). That generality comes with deep coupling: topology, hardware aliases, dirty masks, and QOM object lifetimes live in the same mutable graph, alongside a second implicit address space (`ram_addr_t` in `RAMList`, `qemu/include/system/ramlist.h:37-53`). On the other hand, QEMU's `RamDiscardManager` (`qemu/include/system/ram-discard-manager.h:140-188`) cleanly models sparse populated masks for `virtio-mem` and `guest_memfd`, and its `accel_ioctl_inhibit` mechanism (`qemu/accel/kvm/kvm-all.c:1904-1973`) solves overlapping slot replacement holes.
- **Cloud Hypervisor** avoids priority trees and uses `GuestMemoryAtomic` (`ArcSwap`) for lock-free reads (`cloud-hypervisor/vm-allocator/src/guest_memory.rs:454-518`), while supporting multi-mode snapshots and local `memfds` hot upgrade over UDS `SCM_RIGHTS` (`cloud-hypervisor/vmm/src/lib.rs:1084-1166`). Its weaknesses are instructive too: notification callbacks (`fn region_added(&self, &GuestRegion)`) cannot return errors and call `process::exit(1)` on failure (`cloud-hypervisor/vmm/src/device_manager.rs:898,908`), `AddressManager::move_bar` fails to roll back allocator and `mmio_bus` state on error (`cloud-hypervisor/vmm/src/device_manager.rs:843-858`), and restore leaks memslot IDs (`cloud-hypervisor/vmm/src/memory_manager.rs:2346-2352`).
- **Firecracker** minimizes runtime concurrency by freezing `GuestMemoryMmap` after boot/restore (`firecracker/src/vmm/src/builder.rs:217-239`), backing shared snapshots with a single sealed `MemfdBacking` whose offsets match the snapshot file (`firecracker/src/vmm/src/vstate/memory.rs:1040-1100`), and checking snapshot consistency in pure functions like `VirtioMemState::validate_layout` (`firecracker/src/vmm/src/devices/virtio/mem/persist.rs:38-94`). Its trade-offs are explicit: no ACPI hotplug, VFIO hard-excluded from balloon/`virtio-mem`/pmem (`firecracker/src/vmm/src/resources.rs:301-350`), single-BAR relocation that cannot swap two BAR addresses (`firecracker/docs/device-passthrough.md:288`), and `mprotect(PROT_NONE)` for unplugged `virtio-mem` slots, which kills the VMM with `SIGSEGV` if a malicious guest points a virtio descriptor at an unplugged GPA (`firecracker/docs/memory-hotplug.md:291-295`).

## 4. Our stance on address-space composition: no priority overlap

The biggest structural simplification we **decided** on after our initial survey milestone (M0) (hypothesis H2, Q2) is rejecting QEMU-style priority-based overlapping and `FlatView` flattening.

To be sure we were not throwing away something essential, we audited every source of overlapping regions in QEMU's x86 machine code:

1. `pci_address_space` placed at priority `-1` across `0..UINT64_MAX` under RAM at priority `0` (`qemu/hw/i386/pc.c:556-562,797-812`).
2. PCI BARs and bridge windows overlaid at priority `1`, where `subregion->priority >= other->priority` (`qemu/system/memory.c:2506`) makes the later writer win on equal-priority collisions (`qemu/hw/pci/pci.c:1557-1558,1791-1792`).
3. Legacy chipset and firmware overlays: SMRAM/TSEG/SMBASE (`qemu/hw/pci-host/q35.c:412-426,579-683`), PAM shadow regions (`qemu/hw/pci-host/pam.c:33-70`), `isa-bios`, Option ROMs, and `pflash` ROMD mode (`qemu/hw/i386/x86-bios.c:20-31`, `qemu/hw/i386/pc_sysfw.c:61-65`, `qemu/hw/block/pflash_cfi01.c:255`).
4. VFIO BAR MSI-X table overlays (when `CAP_MSIX_MAPPABLE` is available), sub-page BAR expansion at lowered priority `0`, and hardware quirks (`qemu/hw/vfio/pci.c:1364-1415,1585-1662,1881-1886`, `qemu/hw/vfio/pci-quirks.c:431-440`).

Once a modern VMM drops legacy VGA, PAM, SMRAM/TSEG, `isa-bios`, and `pflash` ROMD, almost all need for a global priority tree disappears. What remains -- guest-reprogrammed BAR conflicts and VFIO MSI-X pages -- has a much cleaner representation.

Our decided model splits GPA placement into two layers:

- **Host-placed regions**: RAM, DIMMs, `virtio-mem` regions, firmware, `virtio-pmem`, and fixed MMIO (LAPIC, IOAPIC, ECAM) are placed by the VMM through an immutable `RangeLedger` (`crates/primitive/src/range_ledger.rs`). Non-overlap is enforced at construction time, and x86-64 architectural holes (including the AMD HyperTransport `1012 GiB..1 TiB` hole, KVM's 3-page TSS and 1-page identity map, and the top 64 KiB of physical address space) must be reserved up front in the fixed layout.
- **Guest-placed BARs**: Because the guest writes BAR registers freely, non-overlap cannot be guaranteed at allocation time. Instead, a pure function computes the active decoded BAR set from the current PCI configuration state:
  1. A BAR decodes only when enabled and completely contained inside the ACPI `_CRS` host-bridge window. Because the host-bridge window is disjoint from RAM by construction, a guest BAR can never shadow RAM. This also eliminates fragile BAR-sizing special cases (such as QEMU filtering `bit 63` artifacts in `qemu/hw/pci/pci.c:1702-1748`).
  2. If two enabled BARs inside the window overlap, **both are excluded from decoding** (symmetric conflict exclusion). Neither first-come-first-served nor last-writer-wins applies. Because decoding is a pure function of current config state rather than incremental single-BAR moves, swapping two BAR addresses works naturally and never depends on guest write order (invariant I8).

We checked this policy against PCIe Base 7.1 and Linux KVM:

- **No conflict priority in PCIe 7.1**: System software is required to construct a consistent, non-overlapping address map (`PCIe Base 7.1` Section 7.5.1.2.1, `specs-pdf-to-txt/NCB-PCI_Express_Base_7.1.txt:66404-66406`; Section 6.23, `:56150-56151`). TDISP explicitly classifies overlapping PF/VF/ROM BARs as configuration errors that must be rejected (Section 11.3.8, `:107032-107037`). Nothing in the specification mandates first-come or last-writer-wins priority.
- **Unclaimed accesses**: Requests outside bridge windows or with `Memory Space Enable` / `I/O Space Enable` cleared terminate as Unsupported Request (UR) (Section 6.2.8.1, `:48702-48703`; Section 7.5.1.1.3, `:65825-65838`). UR completions for reads carry no data, and platforms/Root Complexes synthesize all-1s by convention (Section 2.3.2, `:16836-16857`; Section 6.2.11, `:48865-48895`); Memory Writes are Posted Requests and are silently dropped (Section 6.2.7, `:48654-48659`). (Note that QEMU's unassigned MMIO handler returns `0` instead of all-1s, `qemu/system/memory.c:1314-1341`.)
- **MSI-X without overlay**: PCIe 7.1 Section 7.7.2 requires that non-MSI-X CSRs never share a naturally aligned 4 KiB page with the MSI-X Table or PBA (`specs-pdf-to-txt/NCB-PCI_Express_Base_7.1.txt:71995-72001`), which allows splitting VFIO BAR mmaps into disjoint page-aligned segments instead of overlaying MMIO regions.
- **KVM alignment**: KVM rejects overlapping memslots in the same address space with `-EEXIST` (`linux/Documentation/virt/kvm/api.rst:1398`, `linux/virt/kvm/kvm_main.c:2128-2130`), so a disjoint decoded set maps cleanly to KVM without extra flattening.

Two details remain **deferred or open** here: sub-page (`< 4 KiB`) VFIO BARs and in-BAR MSI-X trapping will take the simplest path (kept out of memslots, all accesses trapped) until we reach VFIO/IOMMU/MSI-X; and the broader concurrent reclaim (Q5), `virtio-mem` slot granularity (Q6), and snapshot file layout (Q10) questions remain open and are the subject of the next four posts.

## Takeaways

- Guest memory is one source of truth projected into multiple independent views (KVM, VMM workers, vhost-user, non-vIOMMU VFIO, snapshots), while `virtio-iommu` mappings remain separate guest-driven state.
- Guest-cooperative memory shrink (ACPI `_EJ0`, `virtio-mem`, `virtio-balloon`) can stall forever; VMM state machines must treat them as asynchronous protocols with desired versus confirmed state.
- Dropping legacy x86 chipset overlays removes the justification for a QEMU-style global priority tree and `FlatView`.
- Combining `RangeLedger` for host-placed regions with window-bounded, symmetrically conflict-excluding pure BAR decoding complies with PCIe Base 7.1 and satisfies KVM's non-overlap requirement by construction.

## References

- Dragonball Evolved docs and code: `docs/scope.md`, `crates/primitive/src/range_ledger.rs`, `crates/memory`
- QEMU 11.1.92: `qemu/include/system/memory.h:560-609`, `qemu/include/system/ramlist.h:37-53`, `qemu/include/system/ram-discard-manager.h:140-188`, `qemu/system/memory.c:638-687,824-836,1085-1175,1314-1341,2506`, `qemu/system/physmem.c:3109-3120`, `qemu/accel/kvm/kvm-all.c:1904-1973`, `qemu/hw/i386/pc.c:556-562,797-812`, `qemu/hw/i386/x86-bios.c:20-31`, `qemu/hw/i386/pc_sysfw.c:61-65`, `qemu/hw/pci/pci.c:1557-1558,1702-1748,1791-1792`, `qemu/hw/pci-host/q35.c:412-426,579-683`, `qemu/hw/pci-host/pam.c:33-70`, `qemu/hw/block/pflash_cfi01.c:255`, `qemu/hw/vfio/pci.c:1364-1415,1585-1662,1881-1886`, `qemu/hw/vfio/pci-quirks.c:431-440`, `qemu/hw/vfio/listener.c:524-620`, `qemu/hw/virtio/virtio-iommu.c:407-472`
- Cloud Hypervisor: `cloud-hypervisor/vmm/src/memory_manager.rs:456-495,2346-2352`, `cloud-hypervisor/vm-allocator/src/guest_memory.rs:454-518`, `cloud-hypervisor/virtio-devices/src/pmem.rs:268`, `cloud-hypervisor/pci/src/vfio.rs:346`, `cloud-hypervisor/vmm/src/device_manager.rs:843-858,898,908`, `cloud-hypervisor/vmm/src/lib.rs:1084-1166`
- Firecracker: `firecracker/src/vmm/src/vstate/memory.rs:38,1040-1100`, `firecracker/src/vmm/src/vstate/vm.rs:84`, `firecracker/src/vmm/src/builder.rs:217-239`, `firecracker/src/vmm/src/vmm_config/memory_hotplug.rs:59-102`, `firecracker/src/vmm/src/devices/virtio/mem/persist.rs:38-94`, `firecracker/src/vmm/src/devices/virtio/pmem/device.rs:288-290`, `firecracker/src/vmm/src/vfio.rs:178`, `firecracker/src/vmm/src/resources.rs:301-350`, `firecracker/docs/device-passthrough.md:288`, `firecracker/docs/memory-hotplug.md:291-295`
- Linux & specs: `linux/virt/kvm/kvm_main.c:729-777,2128-2130`, `linux/Documentation/virt/kvm/api.rst:1398`, `linux/Documentation/userspace-api/iommufd.rst:35-65`, `linux/drivers/acpi/acpi_memhotplug.c:200-202,341-354`, `linux/drivers/acpi/scan.c:548-557`, `linux/drivers/virtio/virtio_mem.c:2476-2512`, `linux/drivers/virtio/virtio_balloon.c:257-266,580-590`, `specs/acpi-6.5/source/06_Device_Configuration.rst:3944-3956,4376`, `specs-pdf-to-txt/virtio-v1.4-cs01.txt:10228-10229,10482-10484,10490-10491,16288,16317-16319,16397-16399,17297-17365`, `specs-pdf-to-txt/NCB-PCI_Express_Base_7.1.txt:16836-16857,48654-48659,48702-48703,48865-48895,56150-56151,65825-65838,66404-66406,71995-72001,107032-107037`
