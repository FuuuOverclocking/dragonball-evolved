# What we learned: a loop of survey, probe, specify, and measure

Series: [Index](README.md) | Previous: [Part 4: Model checking the reclaim protocol](verified-memory-4-model-checking-reclaim.md)

**TL;DR:** Settling the memory subsystem design -- and especially Q5 -- did not come from reading code alone, writing a spec alone, or benchmarking alone. It came from a tight loop of **survey -> probe -> specify -> measure**, where each stage exposed blind spots in the previous one. This closing post distills eight practical lessons from our M0-M2 research as we move from internal design notes into implementing `crates/memory`.

```mermaid
flowchart LR
    Survey["Survey (QEMU, CH, FC, crosvm, Linux, specs)"]
    Probe["Probe (memlab F1-F8: kernel axioms)"]
    Spec["Specify (Q5Retire.tla: broken + fixed variants)"]
    Measure["Measure (S3 F9-F12: reproduce + cost)"]

    Survey -->|"hypotheses & pitfalls"| Probe
    Probe -->|"environment axioms"| Spec
    Spec -->|"counterexample schedules"| Measure
    Measure -->|"refines design & open items"| Survey
```

## 1. Decompose the problem before picking a mechanism

In [Theme 1, Part 5](vmm-memory-5-open-problems.md), we originally framed Q5 as a head-to-head shootout: implement candidates `(b)` (`ArcSwap`) and `(d)` (VM-lifetime VA reservation) in S3 and pick a winner. Once we split Q5 into P1 (publication), P2 (mapping lifetime), P3 (drain barrier), and long-lived readers ([Theme 1, Part 6](vmm-memory-6-publish-and-reclaim.md)), that framing collapsed.

`(d)` and `(c)` (RCU/QSBR grace period) were never rivals -- they solve different halves of the problem:
- `(d)` eliminates P2 use-after-unmap for guest RAM by construction, because RAM mappings are never `munmap`ped at runtime.
- `(c)` supplies the P3 drain barrier that neither `(b)` (`ArcSwap::store` returns immediately without waiting) nor `(d)` provides on its own.
- Per-region/block leases handle long-lived readers (`io_uring` completions, virtqueue ring caches, software IOMMU exports) so a single slow operation cannot hold a global grace period hostage.

## 2. Industry consensus is evidence, not a proof

Surveying QEMU, Cloud Hypervisor, Firecracker, and crosvm turned up a clean 4/4 consensus: none of them calls `munmap` on shrinking guest RAM at runtime. That gave us strong confidence in adopting `(d)` for RAM (and extending it to any future DIMMs in decision **D6**).

Yet consensus on RAM `munmap` masked a deep divergence on P3. Only QEMU had a general reclaim barrier (RCU + `mr->owner` + `MemoryListener`). Our Q5 supplement on crosvm showed the cost of avoiding a unified barrier: crosvm accumulated four separate specialized barriers (`SIGSTOP` for `vmm-swap`, synchronous `UnpinRequest` for CoIOMMU + balloon, bidirectional eventfds for software `virtio-iommu`, and `Tube` RPC for dynamic device mappings). That fragmentation left real composition holes (`NoIommu` VFIO + balloon unguarded, `VfioDmabufUnmap` skipping `vfio_dma_unmap`) and single-client hang hazards. Seeing those concrete failure modes justified building one composable retire protocol instead of patching features one by one.

## 3. Probe the kernel before locking down the model

A formal specification inherits every wrong assumption baked into its environment model. Two focused probes in `crates/vmm/src/memlab/` directly reshaped our architecture before we wrote a line of `crates/memory`:

- **F3 (S4):** replacing a live memslot via `delete_memslot` + `set_memslot` exposed a transition hole in `600/600` rounds (`MmioRead` every round, 1-4 exits per round). That killed any hope that two-step replacement could be treated as "practically atomic" and forced an explicit model for live replacements.
- **F8 (S6):** Linux `fallocate(PUNCH_HOLE)` did not reject or delay discarding a page referenced via `vmsplice` (`iov_iter_get_pages2`), silently splitting guest zeros from the old page (`0x1111_1111`). That proved invariant I7 cannot lean on Linux mm and drove our retire ordering ("revoke DMA projections before crossing the discard commit point").
- **F4 (S8):** measuring `KVM_X86_QUIRK_SLOT_ZAP_ALL` showed an unrelated 2 MiB slot delete slowing a 256 MiB sweep from `~0.8-1.0 ms` to `85.6-93.5 ms`, while disabling the quirk dropped delete latency from `1.78-1.79 ms` to `20.4-21.2 us` and kept the sweep at `0.56-0.75 ms` -- making `disable_slot_zap_all()` a mandatory shell invariant for dynamic-slot VMs.

## 4. Put broken variants inside the same specification

When writing `docs/specs/q5/Q5Retire.tla`, we parameterized `Variant` so `NoBarrier.cfg` and `QSBRWithLongLived.cfg` ran against the exact same reader/writer transitions and invariants as `QSBRLease.cfg` ([Part 4](verified-memory-4-model-checking-reclaim.md)). Watching TLC return a 6-step TOCTOU counterexample for `NoBarrier` and a 7-step offline-lease counterexample for `QSBRWithLongLived` achieved two things at once:

- It proved our safety invariants (`R1_NoReachAfterCommit`, `I7_NoDiscardWhilePinned`) were non-vacuous and actually caught real concurrency bugs.
- It handed us the exact minimal thread schedules to reproduce in the testbed instead of guessing how to stress-test the design.

## 5. Measure what the model predicts

Instead of running disconnected microbenchmarks, we built S3 (`crates/vmm/src/memlab/s3_reclaim.rs`) directly around TLC's two counterexamples and the candidate trade-offs:

- **S3a (F9)** reproduced `NoBarrier.cfg`: with a 2 us (`delay_ns = 2000`) check-to-write gap, `no_barrier` triggered `6/1500` silent host-page reallocations after `punch_hole`; enabling `qsbr` yielded `0/3000`.
- **S3b (F10)** reproduced `QSBRWithLongLived.cfg`: an offline 100 us async I/O thread caused `qsbr_only` to reallocate in `600/600` rounds (100%); adding leases (`qsbr_lease`) brought it to `0/600`.
- **S3c (F11)** quantified why trying to build a P3 barrier out of `Arc` fails at scale: `arc_clone` degraded from `20.90-21.87 ns/iter` (1 worker) to `354.53-414.96 ns/iter` (4 workers) to `1765.95-1929.26 ns/iter` (16 workers), whereas `qsbr` stayed flat at `8.08-8.14 ns/iter` across 1, 4, and 16 workers with `0.4-2.0 us` median writer barriers.
- **S3d (F12)** confirmed the fault boundary: an offline blocked reader finished the grace period in `0.000 ms`, while a reader stuck inside its critical section for 200 ms was caught by the 50 ms watchdog (`lagging = [0]`).

When a formal model predicts a failure window, a real Linux kernel reproduces it on demand, and the verified fix eliminates it at flat `8.1 ns` read cost, confidence rises much faster than from any single method alone.

## 6. Layering shrinks the problem

After F3 showed how visible memslot replacement holes are, we were tempted to pick one global policy for every backing replacement (`Trap` vs `MAP_FIXED` vs vCPU inhibition). Stepping back to ask *when* a guest-accessible backing actually changes revealed that baseline operations do not need live backing replacement at all.

Separating **device-independent host safety** (R1, I3, I7 -- enforced unconditionally by the retire protocol even against a hostile guest) from **device-declared guest-visible semantics** (`RetireRequest { range, trigger, on_violation }`, decision **D2**) shrank the baseline to `Trap` alone. That cleanly deferred `ReadZero` -- along with its `-EFAULT` guest-write hazard (`linux/arch/x86/kvm/mmu/mmu.c:3640-3641`) and `max_map_count` VMA splitting -- until `virtiofs` DAX, `virtio-gpu` blobs, or `vhost-user` `SHMEM_MAP` actually enter scope.

## 7. Keep the toolchain cheap enough to actually use

Formal methods and kernel testbeds only stay part of daily engineering if running them is frictionless:

- **In-crate `#[cfg(test)]` testbed (`memlab`):** reusing `vmm::kvm` without relaxing crate dependency rules kept probes small and runnable with plain `cargo test -p vmm` (33 tests in ~2.4 s in debug mode).
- **`iced-x86` guests:** assembling 32-bit flat protected-mode guests in Rust made S1, S4, S6, and S8 readable and easy to evolve. Catching KVM's in-kernel irqchip `hlt` behavior early -- ending guests via `PORT_DONE` rather than waiting for `KVM_EXIT_HLT` -- saved hours of debugging.
- **Clear boundary between lab shortcuts and production rules:** our testbed may use a test-only `PAGE_SIZE = 0x1000`, while production code in `crates/memory` enforces the rule that formal code must never hardcode page sizes -- querying host page size at runtime, recording backing page size per backing, and keeping guest architecture granularity as a named `arch` constant.
- **Minimal TLA+ setup:** OpenJDK 21 + `tla2tools.jar` + a 50-line `run.sh` checks all five Q5 configurations in ~19 seconds -- fast enough to re-run after every protocol edit.

## 8. What remains open and what comes next

We are explicit about what this loop has **not** settled yet:

- **Single-host, single-kernel data:** all of F1-F12 come from one machine (`Linux 7.0.0-44-generic`, `CONFIG_HZ = 1000`, `Intel(R) Xeon(R) 6982P-C`, `shmem_enabled = never`).
- **Production QSBR memory ordering:** our `memlab` prototype uses `Ordering::SeqCst` everywhere; moving QSBR into `crates/memory` requires an explicit acquire/release and fence proof.
- **Remaining protocol specs and probes:** Q7 hot-add handshakes, Q9 dirty-tracking enable boundaries, true `FOLL_PIN | FOLL_LONGTERM` / VFIO unplug measurements, and KVM instruction-emulator behavior on `KVM_MEMSLOT_INVALID`.
- **Open design choices at M1:** Q4 hot-path access interface (pre-resolved slices vs `VolatileSlice`, binding raw I/O pointers to leases and dirty marking), Q6 exact `virtio-mem` slot granularity, Q11 restore validation strategy, and deferred Q10 snapshot details.

Everything we settled and measured feeds directly into `crates/memory`'s pure decision layer (`MemoryMap`, projections/diff, `RetireState::step`, and property tests), its shell layer, and `memlab` scenario S2.

## Takeaways

- Combining source survey, minimal KVM probes, parameterized TLA+ specs, and targeted measurements caught blind spots that none of the four steps would have caught alone.
- Deliberately modeling broken protocol variants (`NoBarrier`, `QSBRWithLongLived`) turns a TLA+ spec into a generator of concrete testbed scenarios.
- Splitting host safety from device-defined guest semantics kept the baseline minimal (`Trap`) without painting the architecture into a corner.
- Cheap, fast tooling (`#[cfg(test)]` `memlab` with `iced-x86`, ~19-second TLC script) made formal checks part of the normal design loop rather than an afterthought.

## References

- Dragonball Evolved specs and code: `docs/specs/q5/{Q5Retire.tla,README.md,run.sh}`, `crates/memory`
- Testbed code and Linux: `crates/vmm/src/memlab/{mod.rs,backing.rs,guest.rs,interp.rs,qsbr.rs,s3_reclaim.rs}`, `linux/arch/x86/kvm/mmu/mmu.c:3640-3641`
