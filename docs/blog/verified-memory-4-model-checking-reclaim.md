# Model checking the reclaim protocol: two counterexamples and a liveness check

Series: [Index](README.md) | Previous: [Part 3: Kernel facts as axioms](verified-memory-3-kernel-facts-as-axioms.md) | Next: [Part 5: What we learned](verified-memory-5-lessons.md)

**TL;DR:** Before writing any production reclaim code in `crates/memory`, we specified the Q5 retire protocol in TLA+ (`docs/specs/q5/Q5Retire.tla`) and exhaustively checked five configurations with TLC 2.19 in ~19 seconds total (expanded on 2026-12-08 to eight configurations in ~54 seconds after catching a barrier proof-issuance ordering bug; see Section 6). Two intentionally broken configurations (`NoBarrier.cfg` and `QSBRWithLongLived.cfg`) produced 6-step and 7-step counterexamples violating `R1_NoReachAfterCommit` -- the exact failure windows we then reproduced experimentally in S3 (F9 and F10). Enabling both QSBR and per-block leases (`QSBRLease.cfg`, 141,966 distinct states) passed all safety invariants, and `Liveness.cfg` (67,892 distinct states) verified `R3_RetireCompletes` once policy rollbacks are disabled.

## 1. Why model-check Q5 in TLA+

The retire protocol coordinates four concurrent participants: a single-threaded control plane publishing immutable views, online/offline reader threads advancing QSBR epochs, long-lived asynchronous operations holding leases across offline periods, and external projections (KVM, VFIO/IOMMUFD, vhost-user) being revoked or rolled back before a commit point. Unit tests only explore whatever thread schedule happens to occur. TLA+ with TLC lets us exhaustively explore every interleaving of a small finite instance before committing the design to Rust.

## 2. Modeling choices in `Q5Retire.tla`

Each state variable in `docs/specs/q5/Q5Retire.tla` corresponds directly to a concept in our retire design (`docs/specs/q5/README.md` Section 1):

| TLA+ variable | Meaning | Role in the design |
| :--- | :--- | :--- |
| `ver`, `views` | Current published view version (`0..MaxVer`) and plugged-block set per version | Immutable view snapshots (regions + `virtio-mem` bitmap) |
| `rs`, `snap`, `checked` | Reader online/offline state, last loaded version, and validated-but-pending block | QSBR epoch and TOCTOU short critical section |
| `lease` | Block held by a long-lived reader (or `None`) | Fine-grained per-region/block lease across offline waits |
| `proj` | External projection state (`"mapped"` / `"revoked"`) | KVM memslot, VFIO/IOMMUFD, vhost-user projections |
| `bs`, `gpTarget`, `data`, `acked` | Block lifecycle (`"Published"` / `"Retiring"` / `"Discarded"`), grace target version, backing contents (`"valid"` / `"zero"`), guest ack flag | Retire state machine, commit point, and I4 ordering |

Five deliberate simplifications keep the state space small enough for rapid iteration while preserving the concurrency hazards we care about:

1. **One `proj[b]` for all external projections:** KVM, VFIO/IOMMUFD, and vhost-user revoke in parallel and join conjunctively at the barrier, so a single projection variable captures their interleaving with readers and rollback.
2. **At most one lease per reader (`lease[r] \in Blocks \cup {None}`):** sufficient to explore cross-reader, cross-block, and offline-while-leased schedules.
3. **Finite horizon:** `Readers = {r1, r2}`, `Blocks = {b1, b2}`, `MaxVer = 4` (enough for interleaved retirements, rollback + retry, and unplug + re-plug cycles).
4. **Parameterized `Variant`:** one specification accepts `Variant \in {"NoBarrier", "QSBR", "QSBRLease"}`, `LongLived`, and `AllowRollback`, so broken and fixed protocols are judged against the exact same reader/writer transition system.
5. **No guest-compliance assumption:** any online reader can execute `Check(r, b)` and `Write(r)` on any block present in its loaded snapshot at any time. Safety invariants therefore hold even under violating accesses, matching our layered correctness decision (D2).

## 3. Core predicates and properties

The heart of the protocol is the barrier guard before `CommitDiscard` and the reachability predicate checked by `R1_NoReachAfterCommit`. Below are the exact definitions from `docs/specs/q5/Q5Retire.tla`:

```tla
GracePassed(b) == \A r \in Readers : rs[r] = "offline" \/ snap[r] >= gpTarget[b]

LeasesDrained(b) == \A r \in Readers : lease[r] # b

\* Shell samples the lease count and issues LeasesDrained (split variants only).
ObserveDrained(b) ==
  /\ Variant \in {"QSBRLeaseEarlyObs", "QSBRLeaseOrderedObs"}
  /\ bs[b] = "Retiring"
  /\ ~drainSeen[b]
  /\ LeasesDrained(b)
  /\ (Variant = "QSBRLeaseOrderedObs" => GracePassed(b))
  /\ drainSeen' = [drainSeen EXCEPT ![b] = TRUE]
  /\ UNCHANGED <<ver, views, rs, snap, checked, lease, bs, gpTarget, proj, data, acked>>

Barrier(b) ==
  /\ proj[b] = "revoked"
  /\ CASE Variant = "NoBarrier" -> TRUE
       [] Variant = "QSBR" -> GracePassed(b)
       [] Variant = "QSBRLease" -> GracePassed(b) /\ LeasesDrained(b)
       [] Variant = "QSBRLeaseEarlyObs" -> GracePassed(b) /\ drainSeen[b]
       [] Variant = "QSBRLeaseOrderedObs" -> GracePassed(b) /\ drainSeen[b]

\* Commit point: punch hole (RAM) or munmap (device memory).
CommitDiscard(b) ==
  /\ bs[b] = "Retiring"
  /\ Barrier(b)
  /\ bs' = [bs EXCEPT ![b] = "Discarded"]
  /\ data' = [data EXCEPT ![b] = "zero"]
  /\ UNCHANGED <<ver, views, rs, snap, checked, lease, gpTarget, proj, acked, drainSeen>>
```

And the reachability safety invariant (`docs/specs/q5/Q5Retire.tla`):

```tla
Reachable(b) ==
  \/ proj[b] = "mapped"
  \/ \E r \in Readers : checked[r] = b \/ lease[r] = b
  \/ \E r \in Readers : rs[r] = "online" /\ b \in views[snap[r]]

\* R1 (and I3 when discard means munmap): nothing can reach a discarded block.
R1_NoReachAfterCommit == \A b \in Blocks : bs[b] = "Discarded" => ~Reachable(b)
```

Together with `R1_NoReachAfterCommit` (covering both **R1** and **I3** when discard means `munmap`), the spec checks `I4_AckOrder` (**I4**: ack implies discarded and unreachable), `I7_NoDiscardWhilePinned` (**I7**: discarded implies projection revoked and no active lease), `R2_IntactBeforeCommit` + `PublishedConsistent` (**R2**: contents remain `"valid"` before commit and rollback restores consistency), and the temporal property `R3_RetireCompletes` (**R3**: `\A b \in Blocks : (bs[b] = "Retiring") ~> (bs[b] = "Discarded")`).

## 4. TLC runs (five original + three split-observation)

All configurations run through `docs/specs/q5/run.sh` under `TLC2 Version 2.19 of 08 August 2024 (rev: 5a47802)` and OpenJDK `21.0.13.1` on Linux `7.0.0-44-generic` x86_64 (~19 seconds for the original five, ~54 seconds across all eight including the 2026-12-08 split-observation variants; `docs/specs/q5/README.md` Section 4):

| Config | Parameters | Result | Distinct / generated states | TLC time |
| :--- | :--- | :--- | :--- | :--- |
| `NoBarrier.cfg` | `NoBarrier`, `LongLived=FALSE`, `AllowRollback=TRUE` | Violates `R1_NoReachAfterCommit` (expected) | 1,179 / 2,190 | 00s |
| `QSBR.cfg` | `QSBR`, `LongLived=FALSE`, `AllowRollback=TRUE` | `No error has been found` | 19,734 / 89,695 | 01s |
| `QSBRWithLongLived.cfg` | `QSBR`, `LongLived=TRUE`, `AllowRollback=TRUE` | Violates `R1_NoReachAfterCommit` (expected) | 2,315 / 4,547 | 00s |
| `QSBRLease.cfg` | `QSBRLease`, `LongLived=TRUE`, `AllowRollback=TRUE` | `No error has been found` | 141,966 / 852,787 | 01s |
| `Liveness.cfg` | `QSBRLease`, `LongLived=TRUE`, `AllowRollback=FALSE` (`MaxVer=4`) | `No error has been found` | 67,892 / 371,357 | 13s |
| `SplitEarly.cfg` | `QSBRLeaseEarlyObs`, `LongLived=TRUE`, `AllowRollback=TRUE` | Violates `R1_NoReachAfterCommit` (expected) | 13,870 / 37,572 | 00s |
| `SplitOrdered.cfg` | `QSBRLeaseOrderedObs`, `LongLived=TRUE`, `AllowRollback=TRUE` | `No error has been found` | 166,126 / 1,011,531 | 01s |
| `LivenessOrdered.cfg` | `QSBRLeaseOrderedObs`, `LongLived=TRUE`, `AllowRollback=FALSE` (`MaxVer=4`) | `No error has been found` | 86,436 / 483,689 | 31s |

## 5. Walking through the two counterexamples and liveness

Testing broken variants inside the same specification confirms that the invariants actually bite:

- **Counterexample 1 (`NoBarrier.cfg`, 6 steps -- TOCTOU write into a punched block):**
  1. `Init`: `ver = 0`, `views[0] = {b1, b2}`, readers offline, blocks `Published` and `mapped`.
  2. `GoOnline(r1)`: `r1` comes online with `snap[r1] = 0`.
  3. `Check(r1, b1)`: `r1` validates `b1` against `views[0]` (`checked[r1] = b1`).
  4. `BeginRetire(b1)`: writer publishes `ver = 1` (`views[1] = {b2}`), `bs[b1] = "Retiring"`, `gpTarget[b1] = 1`.
  5. `RevokeProj(b1)`: external projection is revoked (`proj[b1] = "revoked"`).
  6. `CommitDiscard(b1)`: with no grace-period barrier, the writer discards `b1` (`bs[b1] = "Discarded"`, `data[b1] = "zero"`) while `r1` is still online with `checked[r1] = b1`. `Reachable(b1)` holds, violating `R1_NoReachAfterCommit`.
- **Counterexample 2 (`QSBRWithLongLived.cfg`, 7 steps -- offline lease slips past QSBR):**
  1. `Init`: `ver = 0`, `views[0] = {b1, b2}`.
  2. `GoOnline(r1)`: `r1` loads `snap[r1] = 0`.
  3. `AcquireLease(r1, b1)`: `r1` acquires a long-lived lease (`lease[r1] = b1`) for an in-flight async I/O.
  4. `GoOffline(r1)`: `r1` exits its short critical section and goes offline (`rs[r1] = "offline"`), while `lease[r1] = b1` stays active.
  5. `BeginRetire(b1)`: writer publishes `ver = 1`, `gpTarget[b1] = 1`.
  6. `RevokeProj(b1)`: external projection is revoked.
  7. `CommitDiscard(b1)`: because both `r1` and `r2` are offline, `GracePassed(b1)` holds immediately. Under `Variant = "QSBR"`, `CommitDiscard` fires without checking `LeasesDrained(b1)`, discarding `b1` while `lease[r1] = b1` is still live -- violating `R1_NoReachAfterCommit` (and `I7_NoDiscardWhilePinned`).

For **liveness (`Liveness.cfg`)**, `Fairness` places strong fairness (`SF_vars`) on `Quiescent(r)` and `GoOffline(r)` (because an active reader repeatedly entering and leaving `Check`/`Write` disables and re-enables quiescent transitions) and weak fairness (`WF_vars`) on `Write`, `ReleaseLease`, `RevokeProj`, `CommitDiscard`, and `ReplyGuest`. We also set `AllowRollback = FALSE`: rollback is an intentional policy action (for example returning `BUSY` on timeout), so allowing arbitrary rollbacks would legitimately let an adversarial schedule roll back every retirement forever and prevent completion. With rollbacks turned off, `R3_RetireCompletes` holds across all 67,892 distinct states.

## 6. Cross-checking with S3 and bridging to Rust

The two TLC counterexamples mapped straight onto real kernel races in `crates/vmm/src/memlab/s3_reclaim.rs` ([Theme 1, Part 6](vmm-memory-6-publish-and-reclaim.md)):

- `NoBarrier.cfg` predicted the `6/1500` silent page reallocations observed in S3a at `delay_ns = 2000` (F9), which dropped to `0/3000` with `qsbr`.
- `QSBRWithLongLived.cfg` predicted the `600/600` (100%) reallocations observed in S3b under `qsbr_only` with an offline 100 us async I/O thread (F10), which dropped to `0/600` under `qsbr_lease`.

To preserve the spec's structure when we implement `crates/memory`, we translate the protocol into two Rust patterns (`crates/memory/src/{retire.rs,qsbr.rs,lease.rs}`):

1. **Pure decision convergence:** `fn step(state: RetireState, fact: Fact) -> (RetireState, Vec<Action>)` models the writer transitions without locks, clocks, or syscalls, making rollback equivalence (R2) directly testable with `proptest`.
2. **Compile-time barrier proofs:** typestate transitions (`Region<Published>` -> `Region<Retiring>` -> `Region<Quiesced>`) require three zero-sized tokens (`ProjectionsRevoked`, `GracePeriodPassed`, `LeasesDrained`) produced only by the shell when each barrier finishes, before `Region<Quiesced>::discard(self, ...)` consumes the region by value.

> **Update (2026-12-08):** Reviewing the Rust proof-token sketch exposed an ordering bug masked by the original five configs: because `QSBRLease` evaluated `GracePassed(b) /\ LeasesDrained(b)` in one atomic step inside `CommitDiscard`, it hid what happens if the shell mints the three proof tokens independently. Before the grace period finishes, an online reader holding a stale snapshot can still acquire a new lease on the retiring block, so an early zero observation is unstable. We added `ObserveDrained` and `drainSeen` to `Q5Retire.tla` and checked three new configs: `SplitEarly.cfg` (allowing early observation) produced a 10-step counterexample violating `R1_NoReachAfterCommit` (`BeginRetire -> ObserveDrained -> AcquireLease -> GoOffline -> RevokeProj -> CommitDiscard`), whereas `SplitOrdered.cfg` (166,126 distinct states) and `LivenessOrdered.cfg` (86,436 distinct states, `R3_RetireCompletes`) passed with zero errors. In Rust, `LeasesDrained` can therefore only be minted via `observe_leases_drained(&GracePeriodPassed, &LeaseCounter)` after the grace period has passed (while `ProjectionsRevoked` may still run in parallel).

## 7. Honest limitations

Model checking `Q5Retire.tla` gave us high confidence in the protocol design, not an end-to-end proof of the VMM:

- **Small finite scope:** `2` readers, `2` blocks, `MaxVer = 4`, one aggregated `proj`, and one lease per reader.
- **Atomic projection revocation:** `RevokeProj` abstracts KVM `delete_memslot`, VFIO `UNMAP_DMA`, and vhost-user `REPLY_ACK` as one atomic step rather than modeling internal kernel SRCU or IPC sub-steps.
- **No weak-memory-ordering proof:** `Q5Retire.tla` assumes sequentially consistent state transitions. Our testbed prototype (`crates/vmm/src/memlab/qsbr.rs`) uses `Ordering::SeqCst` everywhere; moving QSBR into `crates/memory` will require a separate memory-ordering argument for relaxed/acquire-release fences.
- **Protocol scope:** this spec covers retirement only, not Q7 hot-add handshakes or Q9 dirty-tracking enable boundaries.
- **Model vs implementation gap:** TLC verifies the TLA+ model, not the Rust code; closing the gap relies on keeping `RetireState::step` structurally aligned with the spec, guarded by typestate and property tests.

## Takeaways

- Specifying Q5 in TLA+ (`Q5Retire.tla`) let us check all five configurations in ~19 seconds before writing `crates/memory`.
- Putting `NoBarrier` and `QSBRWithLongLived` inside the same spec produced concrete 6-step and 7-step counterexamples that proved our invariants non-vacuous and directly guided S3 (`6/1500` in F9, `600/600` in F10).
- `QSBRLease.cfg` (141,966 states) cleared all safety invariants (`R1`, `I3`, `I4`, `I7`, `R2`), and `Liveness.cfg` (67,892 states) cleared `R3_RetireCompletes` with strong fairness on reader quiescence and rollbacks disabled.
- Translating the spec into a pure `step()` function plus zero-sized barrier proofs carries the protocol's invariants cleanly into Rust while staying honest about what remains unverified (memory ordering, Q7 plug, Q9 dirty tracking).

## References

- Dragonball Evolved specs and code: `docs/specs/q5/Q5Retire.tla`, `docs/specs/q5/README.md`, `docs/specs/q5/run.sh`, `docs/specs/q5/{NoBarrier,QSBR,QSBRWithLongLived,QSBRLease,Liveness,SplitEarly,SplitOrdered,LivenessOrdered}.cfg`, `crates/memory/src/{retire.rs,qsbr.rs,lease.rs,view.rs}`
- Testbed code: `crates/vmm/src/memlab/{qsbr.rs,s3_reclaim.rs}`
