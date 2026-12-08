# Kernel facts as axioms: using a mini testbed to keep the model honest

Series: [Index](README.md) | Previous: [Part 2: Invariants before implementations](verified-memory-2-invariants.md) | Next: [Part 4: Model checking the reclaim protocol](verified-memory-4-model-checking-reclaim.md)

**TL;DR:** A formal proof over the wrong kernel model proves nothing about a real VMM. Before writing `crates/memory` or our TLA+ specifications, we built a small `#[cfg(test)]` KVM testbed (`crates/vmm/src/memlab/`) using `iced-x86` to assemble 32-bit flat protected-mode guests and probe Linux 7.0 directly. Each empirical finding (F1-F8) translates into an explicit axiom or obligation in our model (subsequent S3 probes added findings F9-F12 for Q5 reclaim; see [Theme 1, Part 6](vmm-memory-6-publish-and-reclaim.md) and [Part 4](verified-memory-4-model-checking-reclaim.md)), and our cross-thread vCPU kick protocol (`crates/vmm/src/kvm/kick.rs`) gives a concrete preview of the kind of small concurrency protocol we plan to verify in TLA+.

## 1. Why build a KVM testbed before the model?

Every TLA+ specification of a VMM memory protocol has to assume an environment model for Linux KVM and `mm`: does replacing a memslot leave a visible gap? Does `fallocate(PUNCH_HOLE)` reject pinned pages? Does `MADV_DONTNEED` discard `MAP_SHARED` `memfd` pages? If an assumption is subtly wrong -- or if a kernel quirk makes an otherwise valid design unusable -- a verified spec can still produce a broken VMM.

To ground our assumptions in observations before locking down `crates/memory` or TLA+ specs, we built `memlab` as a `#[cfg(test)]` module inside `crates/vmm/src/memlab/`. Putting it in `#[cfg(test)]` inside `vmm` lets it reuse `vmm::kvm` directly without relaxing crate dependency rules, and keeps it clearly marked as research code that can be rewritten or deleted without turning into a second VMM.

Four small building blocks make the testbed fast and self-contained (after adding the S3 reclaim probes, the full 33-test `vmm` suite runs in ~2.4 seconds in debug mode):

1. **Sealed `memfd` + VM-lifetime `Reservation`** (`crates/vmm/src/memlab/backing.rs`), exercising hypothesis H1 directly with `MAP_SHARED | MAP_FIXED` and zero runtime `munmap`.
2. **32-bit flat protected-mode guests assembled with `iced-x86`** (`crates/vmm/src/memlab/guest.rs`, dev-dependency only). Setting `CR0.PE = 1` with paging off and flat 4 GiB code/data segments lets tests access addresses above 1 MiB (up to 4 GiB, sufficient for our 256 MiB sweep and multi-slot probes) without writing page tables or hand-encoding machine bytes. Long mode can be added later only if a scenario needs addresses above 4 GiB.
3. **A single-threaded guest command interpreter (`Interp`)** (`crates/vmm/src/memlab/interp.rs`). For scenarios like S6 (hole-punching) and S8 (`SLOT_ZAP_ALL` refault timing) where we want deterministic interleavings between guest accesses and host operations, the guest loops reading an opcode from `PORT_GATE` (`1` = read, `2` = write, `3` = strided write sweep), takes 32-bit arguments from `PORT_ARG`, and reports results on `PORT_REPORT`:

```rust
// (simplified) crates/vmm/src/memlab/interp.rs
a.set_label(&mut top)?;
a.mov(edx, u32::from(PORT_GATE))?;
a.in_(eax, dx)?;
a.cmp(eax, OP_READ)?;
a.je(op_read)?;
a.cmp(eax, OP_WRITE)?;
a.je(op_write)?;
a.cmp(eax, OP_SWEEP)?;
a.je(op_sweep)?;
// ...
a.set_label(&mut op_read)?;
a.mov(edx, u32::from(PORT_ARG))?;
a.in_(eax, dx)?;
a.mov(eax, dword_ptr(eax))?;
a.mov(edx, u32::from(PORT_REPORT))?;
a.out(dx, eax)?;
a.jmp(top)?;
```

Because each `Interp` method (`read`, `write`, `sweep`) returns while the vCPU is paused in userspace waiting for the next `PORT_GATE` `in`, the host can punch holes or delete memslots with zero concurrency noise.

4. **One subtle KVM quirk caught immediately while building the harness:** because `Lab` creates KVM's in-kernel irqchip (including LAPIC), executing `hlt` in the guest blocks inside KVM waiting for an interrupt rather than returning `KVM_EXIT_HLT`. Guests therefore signal normal termination via `PORT_DONE`, and tests never wait for `VcpuExit::Hlt` (`crates/vmm/src/memlab/guest.rs`).

## 2. Turning findings F1-F8 into model axioms and obligations

On our test host (Linux `7.0.0-44-generic`, `CONFIG_HZ=1000`, `Intel(R) Xeon(R) 6982P-C`, `shmem_enabled = never`), findings F1-F8 already map directly onto environment axioms and design obligations for our pure decision layer and TLA+ specs (subsequent S3 probes added F9-F12 for Q5 reclaim, covered in [Theme 1, Part 6](vmm-memory-6-publish-and-reclaim.md) and [Part 4](verified-memory-4-model-checking-reclaim.md)):

| Finding | Measured kernel fact | Role in our model / specification |
| :--- | :--- | :--- |
| **F1** (S1) | Adjacent memslots with reversed `memfd` offsets handle unaligned straddling loads (`0x6655_4433`) and hole MMIO cleanly. | Validates modeling KVM memslots as disjoint `(GPA range -> backing offset)` projections. |
| **F2** (S4) | In-place `userspace_addr` change returns `EINVAL`; overlapping slot ID returns `EEXIST`. | **Axiom:** The KVM environment has no atomic replace action; replacing a backing must be modeled as two distinct transitions (`DeleteSlot` then `CreateSlot`) with an intermediate unmapped state. |
| **F3** (S4) | 600 of 600 `delete_memslot` + `set_memslot` rounds hit `MmioRead` on a polling guest (1-4 exits/round). | **Obligation:** Any replacement transition over a guest-accessible GPA requires either vCPU suppression, a protocol precondition that the guest does not access that GPA (I4), or an explicit MMIO fallback. |
| **F4** (S8) | Default `SLOT_ZAP_ALL` makes deleting an unrelated 2 MiB slot take `1.78-1.79 ms` and slows a 256 MiB sweep from `~0.8-1.0 ms` to `85.6-93.5 ms`; disabling it drops delete to `20.4-21.2 us` and sweep to `0.56-0.75 ms`. | **Shell invariant:** VMs supporting dynamic memslots must call `KvmVm<NoIrqchip>::disable_slot_zap_all()` before creating vCPUs. |
| **F5** (S8) | `KVM_CAP_NR_MEMSLOTS = 32764`; `set` (`7.6-9.4 us`) and `delete` (`13.6-13.8 us`) medians stay flat from `N = 1` to `509`. | Bounds the cost model for Q6 coarse dynamic slots (hundreds of slots do not degrade ioctl medians on modern kernels). |
| **F6, F7** (S6) | On `MAP_SHARED` sealed `memfd`, `PUNCH_HOLE` and `MADV_REMOVE` free 4 KiB (`12288 -> 8192`) and zero guest views; `MADV_DONTNEED` frees nothing (`12288 -> 12288`) and keeps old bytes. | **Axiom:** Discard on shared `memfd` means `PUNCH_HOLE` / `MADV_REMOVE` (not `MADV_DONTNEED`), and synchronizes EPT without removing the memslot. |
| **F8** (S6) | After `vmsplice` takes a page reference (`iov_iter_get_pages2`), `punch_hole` succeeds (`12288 -> 8192`), guest reads `0`, while the pipe still reads `0x1111_1111`. | **Obligation:** The kernel environment does *not* enforce I7; the VMM protocol must prevent or unmap DMA pins before discarding pages. |

Notice how concrete this makes the future TLA+ specs: we do not have to guess whether KVM's `DeleteSlot` can be abstracted away as atomic with `CreateSlot` (F2 and F3 prove it cannot), or whether Linux mm will throw an error if we forget to check I7 (F8 proves it will not).

## 3. A worked example of protocol reasoning: vCPU kick

To run S4 cleanly -- stopping a guest spinning in an infinite poll loop from the control thread -- we needed our production vCPU kick mechanism in `crates/vmm/src/kvm/kick.rs` and `crates/vmm/src/kvm/vcpu.rs`. Because it is tiny, concurrent, and subtle enough that a single misplaced line causes lost wakeups, it is also a natural first candidate for a TLA+ specification before we tackle the larger Q5/Q7/Q9 protocols.

Here is the protocol as implemented (`crates/vmm/src/kvm/kick.rs` module docs and `crates/vmm/src/kvm/vcpu.rs`):

1. **Requester** publishes its request (for example `stop.store(true, Ordering::Release)` or sending on a channel) and then calls `VcpuKicker::kick()`, which locks the target slot and invokes `pthread_kill(tid, SIGRTMIN)`.
2. **Signal handler (`handle_kick`)** runs on the vCPU thread, reads the thread-local pointer `IMMEDIATE_EXIT` (const-initialized, no destructor, async-signal-safe), and if non-null executes `(*flag).store(1, Ordering::Relaxed)` on `kvm_run.immediate_exit`.
3. **`KvmVcpu::run()`** invokes `KVM_RUN`. On `EINTR`, it clears `immediate_exit` back to `0` and returns `Ok(VcpuExit::Interrupted)`. **On normal exits (`IoOut`, `MmioRead`, etc.), it never clears `immediate_exit`.**
4. **vCPU loop** re-checks all pending requests on every `VcpuExit::Interrupted`.

```rust
// (simplified) crates/vmm/src/kvm/vcpu.rs
pub(crate) fn run(&mut self) -> Result<VcpuExit<'_>, KvmError> {
    let immediate_exit = self.immediate_exit_ptr();
    let exit = match self.fd.run() {
        Ok(exit) => exit,
        Err(err) if err.errno() == libc::EINTR => {
            // Clearing only on EINTR (never on normal exits) ensures a kick
            // arriving in userspace is not lost before the next KVM_RUN.
            unsafe { (*immediate_exit).store(0, Ordering::Relaxed) };
            return Ok(VcpuExit::Interrupted);
        }
        Err(err) => return Err(kvm_op(KvmOp::Run)(err)),
    };
    Ok(match exit { /* ... */ })
}
```

Why is no wakeup lost? Walk through the three places the vCPU thread can be when `kick()` runs (this is an informal safety argument, not yet a machine-checked proof):

- **Case 1: vCPU is inside guest execution (`KVM_RUN`).** The signal interrupts `KVM_RUN`, KVM returns `EINTR`, `handle_kick` runs on syscall exit setting `immediate_exit = 1`, `run()` clears it to `0` and returns `Interrupted`, and the loop observes the published request.
- **Case 2: vCPU is in userspace before entering `KVM_RUN` (for instance handling a normal `IoOut` exit, or just before its first `run()`).** Either `handle_kick` runs before `KVM_RUN` and sets `immediate_exit = 1` (causing `KVM_RUN` to return `EINTR` immediately without entering the guest), or the signal is still pending when `KVM_RUN` enters the kernel (causing KVM to see `signal_pending` and return `EINTR`). Because normal exits never clear `immediate_exit`, the flag survives until `KVM_RUN` consumes it as `EINTR`.
- **Case 3: a second kick arrives between `run()` clearing `immediate_exit = 0` and the vCPU loop checking pending requests.** The loop checks and sees the request immediately; `immediate_exit` stays `1`, causing at most one harmless spurious `Interrupted` on the next `run()`, never a lost wakeup.

And on teardown (`Drop for BoundVcpu`, `crates/vmm/src/kvm/kick.rs:117-128`), `BoundVcpu` is `!Send` so drop always runs on the bound thread: it locks the mutex, sets `*target = None` (stopping future `pthread_kill` calls), clears the thread-local `IMMEDIATE_EXIT` to null with a `SeqCst` compiler fence, and only then lets `KvmVcpu` unmap `kvm_run`. Our unit tests (`kick_interrupts_running_guest`, `kick_before_run_is_not_lost`, `kick_after_unbind_returns_false`, `bind_twice_on_same_thread_fails`) exercise these edges directly, and turning this informal 3-case argument into a small TLA+ module is an ideal warmup for M3.

## 4. Limits of empirical probes

Testing against `/dev/kvm` keeps our model honest, but we are explicit about what probes do **not** give us:

- **Single host and single kernel:** All numbers in F1-F8 come from one machine (Linux `7.0.0-44-generic`, `CONFIG_HZ=1000`, `Intel(R) Xeon(R) 6982P-C`, `shmem_enabled = never`). Different kernels, `CONFIG_HZ` values, transparent hugepage settings, or AMD/aarch64 CPUs can change timings and secondary paths (as we already saw with Intel VMX / AMD AVIC APIC access pages in Part 3 of Theme 1).
- **Observations are not guarantees:** Passing a 200-round stress probe does not prove absence of races under adversarial scheduling; it only rules out false assumptions and supplies concrete axioms. Proving the protocols still requires TLA+ and TLC -- which we have now completed for Q5 in [Part 4](verified-memory-4-model-checking-reclaim.md), while Q7 hot-add and Q9 dirty tracking remain ahead.
- **Gaps still to probe:** We have not yet probed KVM's instruction-emulator path on `KVM_MEMSLOT_INVALID`, true `FOLL_PIN | FOLL_LONGTERM` pinning (`io_uring` registered buffers / VFIO), or VFIO unplug ordering.

## Takeaways

- An in-crate `#[cfg(test)]` KVM lab (`memlab`) with `iced-x86` guests and a deterministic PIO interpreter lets us test kernel assumptions directly in under a second.
- Empirical findings F1-F8 translate directly into environment axioms (no atomic memslot replace, `MADV_DONTNEED` ineffective on shared `memfd`) and model obligations (vCPU suppression or MMIO fallback on replacement, VMM-enforced I7, disabling `SLOT_ZAP_ALL`).
- The cross-thread vCPU kick protocol (`kick.rs` + `vcpu.rs`) illustrates why small state-transition rules -- like clearing `immediate_exit` only on `EINTR` -- belong in explicit protocol reasoning and make good initial TLA+ targets.
- Probes record facts on one host/kernel; they keep formal models grounded, but they complement rather than replace formal specifications.

## References

- Dragonball Evolved code: `crates/vmm/src/kvm/{kick.rs,vcpu.rs,vm.rs}`, `crates/vmm/src/memlab/{mod.rs,backing.rs,guest.rs,interp.rs,s1_static_layout.rs,s4_replace_slot.rs,s6_discard.rs,s8_slots.rs}`
- Linux: `linux/virt/kvm/kvm_main.c:2112-2130`, `linux/arch/x86/kvm/mmu/mmu.c:7710-7741`, `linux/fs/splice.c:1413`
