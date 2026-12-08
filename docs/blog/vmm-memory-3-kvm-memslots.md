# KVM memslots in practice: no atomic replace, visible holes, and a quirk worth disabling

Series: [Index](README.md) | Previous: [Part 2: Backing guest RAM](vmm-memory-2-backing-and-lifetime.md) | Next: [Part 4: When DMA meets discard](vmm-memory-4-dma-pinning-and-discard.md)

**TL;DR:** Probing KVM memslots directly on Linux 7.0 exposed four concrete constraints that any VMM memory model has to live with: (1) KVM offers no atomic ioctl to swap a memslot's host backing (`EINVAL` in place, `EEXIST` on overlap); (2) deleting and recreating a memslot while a guest polls it exposed the transition hole as `MmioRead` in 600 out of 600 rounds; (3) the default `KVM_X86_QUIRK_SLOT_ZAP_ALL` makes deleting an unrelated 2 MiB slot force an ~87 ms refault storm over a 256 MiB slot, which drops to ~0.6 ms once disabled; and (4) on Linux 6.18+, registering initial memslots after `KVM_CREATE_IRQCHIP` stalls for 2-3 jiffies even with zero vCPUs running.

## 1. No atomic backing replacement (F2) and visible transition holes (F3)

`KVM_SET_USER_MEMORY_REGION(2)` supports only four state transitions (`linux/virt/kvm/kvm_main.c:2089-2126`, `linux/Documentation/virt/kvm/api.rst:1407-1409`): `CREATE`, `DELETE`, `MOVE` (changing `guest_phys_addr` only), and `FLAGS_ONLY` (toggling `KVM_MEM_LOG_DIRTY_PAGES`). Changing `userspace_addr`, resizing `npages`, or flipping `KVM_MEM_READONLY` on an existing slot is rejected with `-EINVAL` (`linux/virt/kvm/kvm_main.c:2112-2118`). Creating a second slot at an overlapping GPA returns `-EEXIST` (`linux/virt/kvm/kvm_main.c:2127-2130`).

**Host environment for all KVM probes in this post (unless noted otherwise):** Linux `7.0.0-44-generic` (`CONFIG_HZ=1000`), `Intel(R) Xeon(R) 6982P-C`, `/sys/kernel/mm/transparent_hugepage/shmem_enabled = never`.

Our probe `kvm_rejects_in_place_backing_change` (`crates/vmm/src/memlab/s4_replace_slot.rs`, finding **F2**) confirmed both error codes directly against `/dev/kvm`: replacing slot 1's backing HVA in place returns `EINVAL`, and registering slot 2 over the same GPA returns `EEXIST`. Therefore, replacing a memslot's backing (or changing its size or read-only flag) is always a two-step `DELETE` + `CREATE` sequence.

What does a running guest observe during that two-step gap? In `replace_slot_while_guest_reads` (`crates/vmm/src/memlab/s4_replace_slot.rs`, finding **F3**), a 32-bit guest spun in a tight loop reading GPA `0x20_0000` and reporting any value change over PIO, while the control thread alternated slot 1 between backing A (`0xaaaa_aaaa`) and backing B (`0xbbbb_bbbb`) 200 times via `delete_memslot(1)` followed immediately by `set_memslot(1)`. Whenever the guest trapped with `MmioRead` at `0x20_0000`, the host returned a sentinel `0x5e5e_5e5e`.

Across three independent runs (600 replacements total, default quirks):

| Run | Hole observed (rounds / 200) | Total MMIO exits | Max MMIO exits in one round | `delete_memslot` med / max (us) | `set_memslot` med / max (us) |
| :--- | :--- | :--- | :--- | :--- | :--- |
| Run 1 | 200 / 200 | 386 | 4 | 65.7 / 81.0 | 11.7 / 81.5 |
| Run 2 | 200 / 200 | 388 | 4 | 65.7 / 103.2 | 9.9 / 49.8 |
| Run 3 | 200 / 200 | 377 | 3 | 65.7 / 135.5 | 9.9 / 33.2 |

Every single replacement (600 of 600) hit the transition hole and produced 1 to 4 `MmioRead` exits. All 600 rounds satisfied the safety assertion: every report sequence was `[0x5e5e_5e5e, new]`, with zero corrupted third values and zero stale-value rollbacks.

The design takeaway for Q5 and Q6 is unambiguous: you cannot assume `DELETE` + `CREATE` is "too fast for the guest to notice." Any operation that replaces a backing under a guest-accessible GPA (such as BAR remapping or splitting/merging a region) must either suppress vCPUs across the window (as QEMU does with `accel_ioctl_inhibit`, `qemu/accel/kvm/kvm-all.c:1904-1973`), guarantee by protocol that the guest will not access the range during the transition (invariant I4), or handle the resulting MMIO exit explicitly.

Even inside a single `DELETE` or `MOVE` ioctl, KVM's two-phase `KVM_MEMSLOT_INVALID` mechanism only retries regular TDP page faults (`RET_PF_RETRY`, `linux/arch/x86/kvm/mmu/mmu.c:4794-4799`). If the guest happens to hit the x86 instruction emulator during Phase 1, KVM converts `KVM_MEMSLOT_INVALID` into `KVM_EXIT_MMIO` for historical ABI reasons (`linux/arch/x86/kvm/x86.c:5146-5188`). We have not yet built a dedicated probe for the emulator path; it stays on our list of unprobed items.

## 2. Disabling KVM_X86_QUIRK_SLOT_ZAP_ALL (F4) and slot-count scaling (F5)

On a default x86 KVM VM, `KVM_X86_QUIRK_SLOT_ZAP_ALL` is enabled (`linux/arch/x86/kvm/x86.c:145`). Deleting or moving **any** single memslot causes `kvm_arch_flush_shadow_memslot` to zap all SPTEs across the entire VM rather than just the affected slot's GFN range (`linux/arch/x86/kvm/mmu/mmu.c:7710-7741`, `linux/Documentation/virt/kvm/api.rst:8740-8748`).

To measure the actual penalty, `s8_slot_zap_all_refault_cost` (`crates/vmm/src/memlab/s8_slots.rs`, finding **F4**) created a 256 MiB sweep slot (slot 1, 65,536 4 KiB pages because `shmem_enabled = never`) and an unrelated 2 MiB probe slot (slot 2). Our deterministic guest interpreter swept every 4 KiB page of slot 1 once cold (`t_cold`), three times warm (`t_warm`), and then across 5 rounds after `delete_memslot(2)` and after `set_memslot(2)`. We ran the probe three times comparing default quirks against `KvmVm<NoIrqchip>::disable_slot_zap_all()`:

| Run | Config | `t_cold` (ms) | `t_warm` (ms) | `t_del` (us) | `t_after_del` (ms) | `t_set` (us) | `t_after_set` (ms) |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| Run 1 | `default` | 213.17 | 1.00 | 1782.1 | 85.60 | 26.3 | 0.62 |
| Run 1 | `slot_zap_all_disabled` | 208.87 | 0.61 | 20.8 | 0.56 | 15.6 | 0.71 |
| Run 2 | `default` | 212.54 | 1.00 | 1794.2 | 93.46 | 30.0 | 0.71 |
| Run 2 | `slot_zap_all_disabled` | 210.76 | 0.65 | 20.4 | 0.59 | 13.1 | 0.97 |
| Run 3 | `default` | 210.76 | 0.79 | 1792.4 | 87.00 | 29.1 | 0.63 |
| Run 3 | `slot_zap_all_disabled` | 208.74 | 0.83 | 21.2 | 0.75 | 16.1 | 0.78 |

With default quirks, deleting an unrelated 2 MiB slot took ~1.79 ms by itself and pushed the subsequent 256 MiB sweep from ~0.8-1.0 ms to **85.6-93.5 ms** (~85-110x slower) as all 65,536 SPTEs refaulted. Disabling `KVM_X86_QUIRK_SLOT_ZAP_ALL` cut `delete_memslot` to **20.4-21.2 us** (~85x faster) and kept the post-delete sweep at **0.56-0.75 ms**, indistinguishable from a warm sweep. Adding a slot (`set_memslot`) did not trigger global SPTE invalidation in either configuration.

Because this is a VM-wide configuration, we exposed it directly on the pre-vCPU typestate of `KvmVm`:

```rust
// crates/vmm/src/kvm/vm.rs
impl KvmVm<NoIrqchip> {
    pub(crate) fn disable_slot_zap_all(&self) -> Result<(), KvmError> {
        let cap = kvm_enable_cap {
            cap: KVM_CAP_DISABLE_QUIRKS2,
            args: [u64::from(KVM_X86_QUIRK_SLOT_ZAP_ALL), 0, 0, 0],
            ..Default::default()
        };
        self.fd.enable_cap(&cap).map_err(kvm_op(KvmOp::EnableCap))
    }
}
```

Next, we checked whether slot count itself slows down memslot updates (`s8_memslot_update_latency_vs_slot_count`, finding **F5**). On this host, `KVM_CAP_NR_MEMSLOTS` reported **32764** (x86 `SHRT_MAX - 3`, `linux/include/linux/kvm_host.h:714-715`, `linux/arch/x86/include/asm/kvm_host.h:78`; older kernels cap this at 509). Pre-populating a bare `KvmVm<NoIrqchip>` with `N` in `{1, 32, 128, 509}` slots and running 50 `set` + `delete` iterations of slot `N` across three runs showed flat median latency:

| Config | `N` | Run 1 `set` / `del` med (us) | Run 2 `set` / `del` med (us) | Run 3 `set` / `del` med (us) | Max tail observed across runs (us) |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `default` | 1 | 9.4 / 13.7 | 8.2 / 13.6 | 8.2 / 13.6 | 14.3 / 18.6 |
| `default` | 32 | 8.5 / 13.7 | 8.1 / 13.6 | 7.8 / 13.6 | 15.6 / 18.7 |
| `default` | 128 | 8.1 / 13.6 | 8.3 / 13.6 | 8.3 / 13.7 | 3010.5 / 17.9 |
| `default` | 509 | 8.3 / 13.8 | 8.3 / 13.8 | 8.1 / 13.7 | 15.0 / 23.2 |
| `slot_zap_all_disabled` | 1 | 7.6 / 13.6 | 7.8 / 13.7 | 7.7 / 13.7 | 16.2 / 18.8 |
| `slot_zap_all_disabled` | 32 | 7.9 / 13.6 | 7.9 / 13.6 | 7.8 / 13.7 | 15.2 / 17.6 |
| `slot_zap_all_disabled` | 128 | 8.1 / 13.6 | 8.2 / 13.6 | 7.9 / 13.7 | 15.0 / 18.1 |
| `slot_zap_all_disabled` | 509 | 8.3 / 13.7 | 7.9 / 13.6 | 8.3 / 13.7 | 15.0 / 3015.4 |

Medians stay flat at `7.6-9.4 us` (`set`) and `13.6-13.8 us` (`delete`) up to 509 slots (with occasional ~3 ms tail spikes). On modern kernels, a few hundred dynamic slots are not a control-plane bottleneck; the real traps are leaving `SLOT_ZAP_ALL` enabled and respecting the 509-slot ceiling on older kernels (plus aligning GPA and HVA low 21/30 bits so KVM does not disable 2 MiB / 1 GiB hugepages for the whole slot, `linux/arch/x86/kvm/x86.c:10215-10244`).

## 3. The Linux 6.18+ irqchip / SRCU startup delay

While reviewing Firecracker's boot ordering (`firecracker/src/vmm/src/vstate/vm.rs:234-239`), we ran an independent kernel investigation and benchmark against `/dev/kvm`. The surprising fact: **even with zero vCPUs created and zero `kvm->srcu` readers, registering a memslot right after `KVM_CREATE_IRQCHIP` blocks for 2-3 jiffies.**

Here is why:

1. `KVM_CREATE_IRQCHIP` registers PIC (3 times, `linux/arch/x86/kvm/i8259.c:608-617`) and IOAPIC (1 time, `linux/arch/x86/kvm/ioapic.c:734`); `KVM_CREATE_PIT2` registers PIT (2 times, `linux/arch/x86/kvm/i8254.c:774-781`); `KVM_IOEVENTFD` calls the same registration path (`linux/virt/kvm/eventfd.c:903`). Since Linux 6.18 (commit `7d9a0273c459`), `kvm_io_bus_register_dev` frees the old bus asynchronously via `call_srcu(&kvm->srcu, ...)` (`linux/virt/kvm/kvm_main.c:6136`), starting a **normal (non-expedited)** Tree SRCU grace period (`linux/kernel/rcu/srcutree.c:1648-1652`).
2. A normal grace period transitions `srcu_gp_seq` from `SRCU_STATE_IDLE` to `SRCU_STATE_SCAN1` and queues `process_srcu` with `SRCU_INTERVAL` (1 jiffy) delay (`linux/kernel/rcu/srcutree.c:693,730-753,1193-1212,2351-2366`). Combined with timer-wheel rounding (`linux/kernel/time/timer.c:537`), `process_srcu` sleeps 1-3 jiffies before its first scan, even when zero readers exist.
3. The following `KVM_SET_USER_MEMORY_REGION` calls `synchronize_srcu_expedited(&kvm->srcu)` (`linux/virt/kvm/kvm_main.c:1660`), which records `srcu_gp_seq_needed_exp` (`linux/kernel/rcu/srcutree.c:1095-1120`) but **does not wake the already-sleeping delayed work early** (Linux commit `34dc27f02cb3`: "If the current SRCU grace period is already waiting, that wait will complete before the expediting takes effect."). Once `process_srcu` wakes and drains both grace periods, `kvm->srcu` returns to `IDLE` and subsequent memslot calls return to ~10 us.

Measured directly on `/dev/kvm` on Linux `7.0.0-44-generic` (`CONFIG_HZ=1000`, Intel Xeon, no running vCPUs):

| Call order | `set_memslot` (slot 0) | `KVM_CREATE_IRQCHIP` | `KVM_CREATE_VCPU(0)` |
| :--- | :--- | :--- | :--- |
| `memslot` -> `irqchip` | 12.0 us | 10.7 us | - |
| `irqchip` -> `memslot` | 2884.3 us (range 1.1-2.9 ms) | 11.4 us | - |
| `irqchip` -> `sleep(3 ms)` -> `memslot` | 10.8 us | - | - |
| `irqchip` -> 4x `memslot` | slot 0: 1441 us; slots 1-3: 11-19 us | - | - |
| `memslot` -> `irqchip` -> `vcpu(0)` | 13.2 us | 12.4 us | 2846.0 us |
| `irqchip` -> `memslot` -> `vcpu(0)` | 2860.9 us | 12.9 us | 34.8 us |

Two boundary conditions matter:

- **The delay scales with `CONFIG_HZ`:** 2-3 jiffies means 2-3 ms at `HZ=1000`, 8-12 ms at `HZ=250`, and 20-30 ms at `HZ=100` (matching Firecracker's "tens of milliseconds").
- **Intel VMX and AMD with AVIC still pay once on `create_vcpu(0)`:** Creating the first vCPU calls `kvm_alloc_apic_access_page` (`linux/arch/x86/kvm/vmx/vmx.c:7586-7590`, `linux/arch/x86/kvm/svm/avic.c:444-456`), which registers `APIC_ACCESS_PAGE_PRIVATE_MEMSLOT` (`linux/arch/x86/kvm/lapic.c:2910-2928`) and triggers `synchronize_srcu_expedited`. Because x86 forbids `KVM_CREATE_IRQCHIP` after `created_vcpus > 0` (`linux/arch/x86/kvm/x86.c:4474-4476`), reordering moves the wait from `set_memslot` to `create_vcpu(0)` on those CPUs (see the last two table rows).

Even so, batching all initial memslots before all `io_bus` registrations (`irqchip`, `PIT2`, `ioeventfd`) caps the stall to at most once on Intel VMX / AMD AVIC (and zero on AMD without AVIC or aarch64) instead of paying 2-3 jiffies on every interleaving; and scheduling >2-3 jiffies of non-KVM work (such as loading the kernel image) between `create_irqchip` and `create_vcpu(0)` hides that last wait in the background.

We encoded this two-phase lifecycle directly in `KvmVm`'s typestate:

```rust
// (simplified) crates/vmm/src/kvm/vm.rs
pub(crate) struct NoIrqchip;
pub(crate) struct IrqchipReady;

pub(crate) struct KvmVm<S = IrqchipReady> {
    fd: VmFd,
    _state: PhantomData<S>,
}

impl KvmVm<NoIrqchip> {
    pub(crate) fn create(ctx: &KvmContext) -> Result<Self, KvmError> { /* ... */ }
    pub(crate) fn create_irqchip(self) -> Result<KvmVm<IrqchipReady>, KvmError> { /* ... */ }
}

impl<S> KvmVm<S> {
    pub(crate) unsafe fn set_memslot(/* ... */) -> Result<(), KvmError> { /* ... */ }
    pub(crate) fn delete_memslot(&self, slot: MemslotId) -> Result<(), KvmError> { /* ... */ }
}

impl KvmVm<IrqchipReady> {
    pub(crate) fn create_vcpu(&self, id: VcpuId) -> Result<KvmVcpu, KvmError> { /* ... */ }
}
```

## 4. Slot ID replay (H4 adopted) and allocator lessons

Our survey found concrete bugs in dynamic slot allocators:

- **Cloud Hypervisor** saves `state.slot` and `next_memory_slot` in snapshots, but restore initializes the counter from `data.next_memory_slot` with an empty `free_list` and allocates fresh slot IDs instead of replaying `state.slot`, permanently leaking old slot IDs across restore/upgrade cycles while never checking `KVM_CAP_NR_MEMSLOTS` (`cloud-hypervisor/vmm/src/memory_manager.rs:2346-2352`).
- **Firecracker** intentionally recomputes slot IDs on restore rather than persisting them (`firecracker/src/vmm/src/vstate/vm.rs:555-577`), but its runtime `next_kvm_slot(slot_cnt)` never recycles freed IDs and checks `max_memslots <= next` instead of `next + slot_cnt > max_memslots` (`firecracker/src/vmm/src/vstate/vm.rs:448-458`, `firecracker/src/vmm/src/devices/virtio/pmem/device.rs:141-145`).

Because KVM exposes slot IDs directly in its dirty-log and dirty-ring UAPIs (`linux/Documentation/virt/kvm/api.rst:367,5078,8899`), we **adopted hypothesis H4** at our M0 review: slot IDs and GPA placements are recorded in `primitive`'s `IdLedger` and `RangeLedger` and replayed on restore, guarded by pure deserialization validation (modeled on Firecracker's `VirtioMemState::validate_layout`). For `virtio-mem`, we decided on a **coarse dynamic slot** strategy (`block < slot < region`); the exact slot granularity remains open pending the rest of scenario S8.

## Takeaways

- KVM has no atomic backing-swap ioctl (F2), and `delete_memslot` + `set_memslot` exposed the hole as `MmioRead` in 600 of 600 rounds on a polling guest (F3).
- Disabling `KVM_X86_QUIRK_SLOT_ZAP_ALL` via `KVM_CAP_DISABLE_QUIRKS2` eliminates global EPT refault storms (~87 ms down to ~0.6 ms over 256 MiB) and speeds up deleting an unrelated 2 MiB slot by ~85x (F4).
- On Linux 7.0, `KVM_CAP_NR_MEMSLOTS` is 32764 and memslot update medians stay flat (`~8-14 us`) from 1 to 509 slots (F5).
- Registering initial memslots before `irqchip`/`PIT2`/`ioeventfd` avoids repeated 2-3 jiffy SRCU stalls on Linux 6.18+; scheduling kernel loading between `create_irqchip` and `create_vcpu(0)` hides the remaining Intel VMX / AMD AVIC wait.
- Recording and replaying slot IDs via `IdLedger` (H4) avoids both allocator leaks and restore recomputation drift.

## References

- Dragonball Evolved code: `crates/vmm/src/kvm/vm.rs`, `crates/vmm/src/memlab/s4_replace_slot.rs`, `crates/vmm/src/memlab/s8_slots.rs`, `crates/memory/src/project.rs`
- Linux: `linux/virt/kvm/kvm_main.c:1660,2089-2130,6136`, `linux/virt/kvm/eventfd.c:903`, `linux/arch/x86/kvm/x86.c:145,4474-4476,5146-5188,10215-10244`, `linux/arch/x86/kvm/mmu/mmu.c:4794-4799,7710-7741`, `linux/arch/x86/kvm/i8259.c:608-617`, `linux/arch/x86/kvm/ioapic.c:734`, `linux/arch/x86/kvm/i8254.c:774-781`, `linux/arch/x86/kvm/vmx/vmx.c:7586-7590`, `linux/arch/x86/kvm/svm/avic.c:444-456`, `linux/arch/x86/kvm/lapic.c:2910-2928`, `linux/include/linux/kvm_host.h:714-715`, `linux/arch/x86/include/asm/kvm_host.h:78`, `linux/kernel/rcu/srcutree.c:693,730-753,1095-1120,1193-1212,1648-1652,2351-2366`, `linux/kernel/time/timer.c:537`, `linux/Documentation/virt/kvm/api.rst:367,1407-1409,5078,8740-8748,8899`
- Reference VMMs: `qemu/accel/kvm/kvm-all.c:1904-1973`, `cloud-hypervisor/vmm/src/memory_manager.rs:2346-2352`, `firecracker/src/vmm/src/vstate/vm.rs:234-239,448-458,555-577`, `firecracker/src/vmm/src/devices/virtio/pmem/device.rs:141-145`
