# Memory Subsystem Research Blog

We are refactoring Dragonball Evolved, a Rust KVM VMM, with an emphasis on explicit ownership, pure decision logic, and formal verifiability. Before locking down our memory subsystem crates, we surveyed QEMU, Cloud Hypervisor, Firecracker, `vm-memory`, Linux KVM/mm/VFIO/IOMMUFD, and hardware specifications, and built an in-crate KVM testbed to measure real kernel behavior. This series records what we have learned, what we have decided, and what remains open.

**Conventions:** Labels such as Q2, H1, I7, S4, F3, D1, and M0 come from our internal memory research notes (research questions Q1-Q12, working hypotheses H1-H5, invariants I1-I8 and R1-R3, `memlab` scenarios S1-S8, empirical findings F1-F12, and Q5 design decisions D1-D6). Committed artifacts live in `crates/memory`, `crates/vmm/src/memlab/`, and the Q5 TLA+ specification ([docs/specs/q5/](../specs/q5/README.md)). Code citations are paths relative to the upstream reference trees vendored under `.references/` (QEMU 11.1.92, Linux 7.4-rc5, Cloud Hypervisor, Firecracker, crosvm commit `9596d8cb7`, `vm-memory 0.18.0`, and specifications).

> Status: work in progress, last updated 2026-12-07.

## Theme 1: Memory in a Modern VMM

1. [What a VMM memory subsystem actually has to do](vmm-memory-1-landscape.md) -- One guest address space projected into many views, dynamic operations with an untrusted guest, three reference VMM architectures, and why we drop priority-based overlapping.
2. [Backing guest RAM: sealed memfd, MAP_SHARED, and a VA reservation that lives as long as the VM](vmm-memory-2-backing-and-lifetime.md) -- Why we default guest RAM to sealed `memfd` with `MAP_SHARED`, VM-lifetime virtual address reservations (hypothesis H1), measured discard semantics, and pitfalls from the survey.
3. [KVM memslots in practice: no atomic replace, visible holes, and a quirk worth disabling](vmm-memory-3-kvm-memslots.md) -- Empirical probes of memslot replacement holes, `KVM_X86_QUIRK_SLOT_ZAP_ALL` refault cost, slot-count scaling, the Linux 6.18+ `irqchip` SRCU delay, and slot ID replay.
4. [When DMA meets discard: pinning, split views, and invariant I7](vmm-memory-4-dma-pinning-and-discard.md) -- Why Linux mm does not block discard on pinned pages, our `vmsplice` split-view probe, VFIO/IOMMUFD constraints, and how the retire protocol settles unplug ordering.
5. [Open problems: publishing views, reclaiming memory, tracking dirty pages](vmm-memory-5-open-problems.md) -- Reclaim candidates for concurrent readers, dirty-page tracking pitfalls, deferred snapshot choices, and the next testbed scenarios.
6. [Publishing and reclaiming memory views: three problems, QSBR, and leases](vmm-memory-6-publish-and-reclaim.md) -- Splitting Q5 into P1/P2/P3 plus long-lived readers, crosvm's four ad-hoc barriers, our QSBR + lease retire protocol, S3 measurements (F9-F12), layered correctness, and finalized decisions D1-D6.

## Theme 2: Toward Verifiable Memory in a Rust VMM

1. [Designing a Rust VMM for verification: decisions as pure data, effects at the edge](verified-memory-1-architecture.md) -- Pure immutable state transitions, replayable ledgers, distinct address types, typestate, capabilities, and confining `vm-memory` to a thin adapter layer.
2. [Invariants before implementations: I1-I8 and how we plan to check them](verified-memory-2-invariants.md) -- Splitting memory invariants into pure-data properties (property tests now, Kani/Verus later) and concurrency protocols (TLA+ before implementation), with examples from `crates/primitive`.
3. [Kernel facts as axioms: using a mini testbed to keep the model honest](verified-memory-3-kernel-facts-as-axioms.md) -- How our `#[cfg(test)]` KVM lab turns measured kernel behavior into explicit model axioms and obligations, plus the vCPU kick protocol as a worked example.
4. [Model checking the reclaim protocol: two counterexamples and a liveness check](verified-memory-4-model-checking-reclaim.md) -- Specifying Q5 in TLA+ (`Q5Retire.tla`), five TLC runs in ~19 s, walking through the 6-step and 7-step counterexamples and liveness, S3 cross-checks, and mapping to Rust typestate.
5. [What we learned: a loop of survey, probe, specify, and measure](verified-memory-5-lessons.md) -- Eight practical lessons from combining source survey, minimal KVM probes, parameterized TLA+ specs, and targeted measurements before implementing `crates/memory`.
