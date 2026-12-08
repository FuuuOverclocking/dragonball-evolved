# Invariants before implementations: I1-I8 and how we plan to check them

Series: [Index](README.md) | Previous: [Part 1: Designing a Rust VMM for verification](verified-memory-1-architecture.md) | Next: [Part 3: Kernel facts as axioms](verified-memory-3-kernel-facts-as-axioms.md)

**TL;DR:** Before implementing `crates/memory`, we wrote down eight explicit memory invariants (I1-I8) and split them into two verification classes: pure-data invariants (I1, I2, I6, I8) that we check with randomized property tests today and keep clean for Kani or Verus later, and concurrency-protocol invariants (I3, I4, I5, I7) that we plan to specify in TLA+ and model-check with TLC before writing their implementations. This post presents I1-I8, shows the property-testing pattern already running in `crates/primitive`, and notes concrete verification lessons from Firecracker and `virtio-queue`.

## 1. Eight invariants, two verification classes

Writing invariants *before* writing code forces every design decision -- and every shortcut -- to answer a concrete question: which invariant does it preserve, and which assumption does it rely on? We started by drafting eight invariants covering our memory subsystem:

| ID | Invariant | Statement | Class | Verification plan |
| :--- | :--- | :--- | :--- | :--- |
| **I1** | Non-overlap | Regions in the memory graph are pairwise disjoint and lie within legal windows. | Pure data | `proptest` now; Kani / Verus later |
| **I2** | Projection consistency | After every committed transaction, every projected view (KVM, VMM access, vhost-user, non-vIOMMU VFIO) equals the projection of the memory graph. | Pure data | `proptest` over abstract view models now; Kani / Verus later |
| **I3** | No dangling access | No reader accesses host memory through a view after that mapping has been unmapped. | Concurrency protocol | Q5 retire model checked with TLC ([Part 4](verified-memory-4-model-checking-reclaim.md)); H1/D6 remove runtime RAM `munmap` |
| **I4** | Guest-visible ordering | RAM announced to the guest is already ready; no view removes RAM before the guest confirms release. | Concurrency protocol | Unplug side checked in Q5 retire model with TLC ([Part 4](verified-memory-4-model-checking-reclaim.md)); Q7 plug handshake TLA+ pending |
| **I5** | Dirty-page completeness | Every write to guest memory while tracking is enabled is recorded by at least one dirty-tracking source. | Concurrency protocol | TLA+ spec (Q9) + TLC before implementation |
| **I6** | Replay consistency | Replaying a snapshot's memory graph and resource ledgers produces a state equivalent to the snapshotted state. | Pure data | `proptest` (including order-independent replay) now; Kani / Verus later |
| **I7** | Pinning constraint | Pages pinned for DMA are never discarded or reclaimed. | Pure data + protocol | Static/decision mutual exclusion + Q5 retire model checked with TLC ([Part 4](verified-memory-4-model-checking-reclaim.md)); real VFIO probe pending |
| **I8** | Order-independent BAR decoding | The decoded BAR set depends only on current PCI config-space state and host-bridge windows, never on guest write order; decoded BARs are pairwise disjoint and disjoint from host-placed regions. | Pure data | `proptest` over arbitrary write permutations now; Kani / Verus later |

Notice why splitting the table in two matters. **Pure-data invariants (I1, I2, I6, I8)** are statements about deterministic functions over finite immutable values: if `replay(records(L)) == L`, or if applying `diff(old, new)` to an abstract KVM slot map produces `project_memslots(new)`, no threads, signals, or kernel timers are involved. Property tests (`proptest`) give immediate executable feedback during prototyping, and keeping the functions small and loop-bounded leaves a straight line to bounded model checking (Kani) or deductive proofs (Verus).

**Protocol invariants (I3, I4, I5, I7)** are fundamentally about interleavings across threads and across the guest/VMM/kernel boundary: a vCPU reading while a slot is deleted, a device worker holding a slice while dirty tracking turns on, a guest ignoring a `virtio-mem` unplug request, or a passthrough device holding a `FOLL_PIN` while a page is discarded. Unit tests cannot enumerate thread schedules reliably. We therefore plan to specify the three concurrency protocols -- **Q5 view publication and reclaim**, **Q7 hotplug/unplug handshakes**, and **Q9 dirty-tracking enable/harvest/disable** -- in TLA+ and check them with TLC at small finite bounds *before* writing their production Rust implementations.

I7 straddles both classes: the static rule "VFIO and balloon are mutually exclusive" belongs in the pure decision layer, whereas the dynamic rule "for `virtio-mem` unplug (or vIOMMU + `virtio-mem`), DMA unmap and discard never leave a pinned page discarded" is a protocol obligation.

## 2. What pure-data verification looks like today in crates/primitive

We did not wait for `crates/memory` to start writing property tests. Both `RangeLedger` (`crates/primitive/src/range_ledger.rs`) and `IdLedger` (`crates/primitive/src/id_ledger.rs`) already encode algebraic properties for I1 (non-overlap) and I6 (replay consistency) directly in `proptest!`:

```rust
// (simplified) crates/primitive/src/range_ledger.rs
proptest! {
    #[test]
    fn range_ledger_invariants(ops in vec(op_strategy(), 0..64)) {
        let window = PioRange::new(PioPort::new(0), PioPort::new(255)).unwrap();
        let mut ledger = RangeLedger::<PioPort, u8>::new();

        for op in ops {
            match op {
                Op::Reserve { start, len, owner } => {
                    // reserve_exact followed by release recovers the exact prior ledger
                    if let Ok(next) = ledger.reserve_exact(range, owner) {
                        let (restored, got_owner) = next.release(range).unwrap();
                        prop_assert_eq!(got_owner, owner);
                        prop_assert_eq!(restored, before);
                        ledger = next;
                    }
                }
                Op::Allocate { len, align_pow, owner } => {
                    // Determinism: calling allocate twice on the same immutable ledger agrees
                    let first = ledger.allocate(window, u64::from(len), align, owner);
                    let second = ledger.allocate(window, u64::from(len), align, owner);
                    prop_assert_eq!(&first, &second);
                    if let Ok((next, range)) = first {
                        prop_assert!(window.contains_range(&range));
                        prop_assert_eq!(u64::from(range.start().raw()) % align, 0);
                        prop_assert_eq!(range.len(), u64::from(len));
                        ledger = next;
                    }
                }
                Op::Release { idx } => { /* release an existing record */ }
            }
        }

        // Pairwise non-overlap and strict ascending order (I1)
        let records: Vec<_> = ledger.records().map(|(r, k)| (r, *k)).collect();
        for pair in records.windows(2) {
            prop_assert!(pair[0].0.last() < pair[1].0.start());
            prop_assert!(!pair[0].0.overlaps(&pair[1].0));
        }

        // Replay consistency and Serde round-trip through replay (I6)
        let replayed = RangeLedger::replay(records.clone()).unwrap();
        prop_assert_eq!(&replayed, &ledger);

        let json = serde_json::to_string(&ledger).unwrap();
        let from_json: RangeLedger<PioPort, u8> = serde_json::from_str(&json).unwrap();
        prop_assert_eq!(&from_json, &ledger);
    }
}
```

A second property test right below it (`range_ledger_replay_is_order_independent`, `crates/primitive/src/range_ledger.rs:379-397`) shuffles the exported `(range, owner)` records randomly and asserts that `RangeLedger::replay(shuffled)` yields the exact same ledger -- checking commutativity of replay directly. `IdLedger` tests the same properties for discrete IDs (`crates/primitive/src/id_ledger.rs:249-317`), plus unit tests confirm that Serde rejects corrupted JSON with overlapping ranges or duplicate IDs (`range_ledger.rs:313-318`).

When we build the pure layer of `crates/memory`, we will extend this exact pattern to I2 and I8:

- For **I2**, generate random sequences of memory-map edits (`old -> new`), compute `ops = diff(old, new)`, apply `ops` to a simple in-memory model of the KVM slot table, and assert that the resulting table equals `project_memslots(new)` with zero overlapping intermediate states (or explicitly flagged `requires_vcpu_inhibit` transitions).
- For **I8**, generate arbitrary BAR write sequences and assert that the decoded BAR set equals the pure function applied to the final config-space state (invariant to write order) and never overlaps either another decoded BAR or any host-placed region.

## 3. Lessons from Kani proofs in the Rust VMM ecosystem

Our M0 survey turned up two concrete, real-world Rust VMM verification examples that directly guide how we structure `crates/memory` so it stays verifier-friendly:

1. **What works well: Firecracker's Kani proofs and pure layout validators.** Firecracker already runs Kani proofs on small, self-contained arithmetic and bitmap components -- specifically `DirtyPages` (`firecracker/src/vmm/src/vstate/memory_slice.rs:309-358`), `set_bits` (`firecracker/src/vmm/src/vstate/memory.rs:3179-3216`), and `iovec` bounds -- and writes cross-component snapshot restore checks as pure functions like `VirtioMemState::validate_layout` (`firecracker/src/vmm/src/devices/virtio/mem/persist.rs:38-94`), which checks alignment, upper bounds, and bit-by-bit consistency between `region.plugged` and `plugged_blocks` before touching any OS resources. Both patterns fit our pure-decision-layer architecture directly.
2. **What causes friction: `virtio-queue 0.18`'s Kani harness bypassing `GuestMemoryMmap`.** In `virtio-queue-0.18.0/src/queue/verification.rs:15-93,327-405`, the authors could not run Kani directly against `vm-memory`'s `GuestMemoryMmap`. Their comments cite two concrete obstacles (`verification.rs:327-333,355-367`): `GuestMemoryMmap`'s `binary_search` loop complicates unwinding, and `GuestMemoryBackend::check_range` defaults to iterating `get_slices().all(...)`, whose termination Kani could not prove. As a workaround, `virtio-queue` had to hand-write a stub `SingleRegionGuestMemory`.

That contrast is the clearest practical argument we found for keeping `crates/memory`'s pure decision layer decoupled from `vm-memory` (H3) and built out of small, bounded functions over plain collections.

## 4. What is not verified yet

To be honest about our current status (updated 2026-12-07):

- `crates/primitive` (`AddrRange`, `RangeLedger`, `IdLedger`) currently runs 10 automated tests (including 4 `proptest` property tests covering I1 and I6).
- The Q5 retire concurrency protocol has been specified in TLA+ (`docs/specs/q5/Q5Retire.tla`) and exhaustively model-checked with TLC across five configurations ([Part 4](verified-memory-4-model-checking-reclaim.md)), cross-checked by S3 probes (F9-F12).
- `crates/memory` implements the pure decision layer and minimal shell layer against these invariants (with property tests covering I1, I2, I6, and R2).
- Q7 hot-add handshakes, Q9 dirty-tracking enable boundaries, and production QSBR weak memory ordering are still ahead of us.
- And formal models are only as faithful as their assumptions about the Linux kernel -- which brings us to [Part 3](verified-memory-3-kernel-facts-as-axioms.md).

## Takeaways

- Defining I1-I8 before coding lets us separate deterministic pure-data invariants (I1, I2, I6, I8) from concurrent protocol invariants (I3, I4, I5, I7).
- `crates/primitive` already checks I1 (non-overlap), determinism, reserve/release inversion, order-independent replay, and Serde-through-replay (I6) using `proptest`.
- Real Rust VMM verification experience (Firecracker's `DirtyPages` Kani proofs versus `virtio-queue`'s need to bypass `GuestMemoryMmap`) shows that keeping decision logic simple, bounded, and isolated from `vm-memory` pays off directly.
- Concurrency protocols are specified in TLA+ and model-checked before their production Rust implementations -- completed for Q5 reclaim ([Part 4](verified-memory-4-model-checking-reclaim.md)), with Q7 hot-add and Q9 dirty tracking next.

## References

- Dragonball Evolved specs and code: `docs/specs/q5/`, `crates/primitive/src/range_ledger.rs:236-399`, `crates/primitive/src/id_ledger.rs:206-318`, `crates/memory`
- Firecracker: `firecracker/src/vmm/src/vstate/memory_slice.rs:309-358`, `firecracker/src/vmm/src/vstate/memory.rs:3179-3216`, `firecracker/src/vmm/src/devices/virtio/mem/persist.rs:38-94`
- `virtio-queue`: `virtio-queue-0.18.0/src/queue/verification.rs:15-93,327-405`
