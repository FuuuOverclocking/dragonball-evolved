# Designing a Rust VMM for verification: decisions as pure data, effects at the edge

Series: [Index](README.md) | Previous: [Theme 1, Part 6: Publishing and reclaiming memory views](vmm-memory-6-publish-and-reclaim.md) | Next: [Part 2: Invariants before implementations](verified-memory-2-invariants.md)

**TL;DR:** Formal verification is much easier to retrofit onto a codebase that was shaped for it from day one than onto a web of shared mutable managers. In Dragonball Evolved, we separate pure, immutable decision logic from OS and KVM side effects, use distinct Rust types for each hardware address and ID space, encode ordering and permissions via typestate and capability values, and keep third-party `vm-memory` types confined to a thin adapter layer outside the decision core.

## 1. Architectural principles before choosing a verifier

We have deliberately not locked in a single formal verification tool yet (Q12; `AGENTS.md`). Whether we end up proving pure-data invariants with Kani, Verus, or another Rust verifier, the code patterns that make verification tractable -- or intractable -- are largely the same:

- **Separate decisions from effects.** State transitions, event convergence, placement ledgers, BAR decoding, and memslot diffing are pure functions over immutable data: no I/O, no wall-clock time, no randomness, no global state. System calls (`mmap`, `madvise`, `fallocate`, KVM ioctls, permission checks) live in a thin outer shell. (We do not force the device data plane through a reducer just for ideological purity; the split applies where decisions and invariants live.)
- **Immutable values and replay instead of recomputation.** State transitions return new values. Resource allocations (GPA ranges, PIO ports, GSIs, memslot IDs) are recorded as data and replayed on restore rather than recomputed from initialization order (`docs/scope.md` 0.2; `AGENTS.md`).
- **Make invalid states unrepresentable.** Different resource spaces use different Rust types. State-machine ordering constraints are encoded in function signatures with typestate and zero-sized types (ZSTs) rather than loose boolean flags or doc comments.
- **Capabilities over ambient state.** Permissions are expressed by holding a value rather than checking a global table or trusting caller discipline.
- **Avoid omniscient managers and `Arc<Mutex<dyn ...>>`.** Trait objects, interior mutability, and intricate iterator chains are difficult to model formally and obscure ownership.

```mermaid
flowchart LR
    Pure["Pure Decision Layer (primitive, memory pure core: immutable data, bounded loops)"]
    Proto["Concurrency Protocol Layer (TLA+ specs: Q5 reclaim, Q7 hotplug, Q9 dirty tracking)"]
    Shell["Thin Effect Shell (vmm::kvm, mmap/memfd, vm-memory compat adapter)"]

    Pure -->|"plans, diffs, validations"| Shell
    Proto -->|"handshake & ordering obligations"| Shell
```

The rest of this post walks through concrete types we have already built in `crates/primitive` and `crates/vmm/src/kvm`, and explains why `vm-memory` stays on the far side of the shell boundary.

## 2. Distinct spaces and closed non-empty intervals

In `vm-memory 0.18`, `GuestAddress` is a single `u64` wrapper reused by convention for GPAs, IOVAs, and virtual addresses (`vm-memory-0.18.0/DESIGN.md:138-141`). In `crates/primitive`, each hardware space has its own transparent newtype (`Gpa(u64)`, `PioPort(u16)`, `Gsi(u32)`, `MemslotId(u16)`, `VcpuId(u32)`), and generic range arithmetic is restricted by a sealed `Address` trait (`crates/primitive/src/address.rs`):

```rust
// (simplified) crates/primitive/src/address.rs
mod sealed {
    pub trait Sealed {}
}

pub trait Address: sealed::Sealed + Copy + Ord + Debug {
    const MIN: Self;
    const MAX: Self;
    fn to_u64(self) -> u64;
    fn from_u64(raw: u64) -> Option<Self>;
}

impl sealed::Sealed for Gpa {}
impl Address for Gpa { /* MIN = 0, MAX = u64::MAX */ }

impl sealed::Sealed for PioPort {}
impl Address for PioPort { /* MIN = 0, MAX = u16::MAX */ }
```

On top of `Address`, `AddrRange<A>` represents a **closed, non-empty** interval `[start, last]` whose invariant (`start <= last` and `len()` fits in `u64`) is enforced both by constructors and by Serde deserialization via `#[serde(try_from = "RawAddrRange<A>")]` (`crates/primitive/src/range.rs`):

```rust
// (simplified) crates/primitive/src/range.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "RawAddrRange<A>", into = "RawAddrRange<A>")]
pub struct AddrRange<A> {
    start: A,
    last: A,
}

impl<A: Address> AddrRange<A> {
    pub fn new(start: A, last: A) -> Option<Self> {
        if start > last {
            return None;
        }
        (last.to_u64() - start.to_u64()).checked_add(1)?;
        Some(Self { start, last })
    }

    pub fn overlaps(&self, other: &Self) -> bool {
        self.start <= other.last && other.start <= self.last
    }
}
```

Using closed intervals `[start, last]` instead of half-open `[start, end)` lets us represent a range reaching `u64::MAX` or `u16::MAX` cleanly without overflow, and forbidding zero-length ranges avoids edge cases like `vm-memory`'s `GuestMemoryRegion::last_addr()` subtracting 1 without checking `len() == 0` (`vm-memory-0.18.0/src/region.rs:52-55`).

## 3. Immutable, replayable ledgers

Host-placed address allocations and discrete ID allocations live in `RangeLedger<A, K>` (`crates/primitive/src/range_ledger.rs`) and `IdLedger<I, K>` (`crates/primitive/src/id_ledger.rs`). Both follow the same pattern:

- Every mutating operation (`reserve_exact`, `allocate`, `release`) takes `&self` and returns a new `Result<Self, ...>` (or `(Self, allocated)`). Nothing is mutated in place.
- `allocate` is deterministic first-fit over a `BTreeMap`.
- `replay` rebuilds a ledger from recorded reservations using `reserve_exact` only -- never `allocate` -- so restore cannot silently drift onto different addresses or slot IDs.
- Deserialization goes through `TryFrom<RawRangeLedger<A, K>>` / `TryFrom<RawIdLedger<I, K>>`, which calls `Self::replay(...)`. A corrupted or tampered snapshot containing overlapping ranges or duplicate slot IDs is rejected at the deserialization boundary before any ledger value can exist in memory.

```rust
// (simplified) crates/primitive/src/range_ledger.rs
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawRangeLedger<A, K>", into = "RawRangeLedger<A, K>")]
pub struct RangeLedger<A: Ord, K> {
    entries: BTreeMap<A, (A, K)>,
}

impl<A: Address, K: Clone + Eq> RangeLedger<A, K> {
    pub fn reserve_exact(
        &self,
        range: AddrRange<A>,
        owner: K,
    ) -> Result<Self, RangeLedgerError<A>> {
        if let Some((&existing_start, &(existing_last, _))) =
            self.entries.range(..=range.last()).next_back()
            && existing_last >= range.start()
        {
            return Err(RangeLedgerError::Overlap { /* ... */ });
        }
        let mut entries = self.entries.clone();
        entries.insert(range.start(), (range.last(), owner));
        Ok(Self { entries })
    }

    pub fn replay(
        records: impl IntoIterator<Item = (AddrRange<A>, K)>,
    ) -> Result<Self, RangeLedgerError<A>> {
        let mut ledger = Self::new();
        for (range, owner) in records {
            ledger = ledger.reserve_exact(range, owner)?;
        }
        Ok(ledger)
    }
}
```

Notice how `crates/primitive` depends only on `serde` and `thiserror` (zero OS, KVM, or `vm-memory` dependencies). It is small, self-contained, and directly testable with property tests.

## 4. Typestate and capabilities at the KVM edge

In the thin KVM shell (`crates/vmm/src/kvm/`), we still use types to enforce ordering and authority rather than runtime checks:

- **Typestate for VM initialization (`crates/vmm/src/kvm/vm.rs`):** `KvmVm<NoIrqchip>` allows creating the VM, disabling VM-wide quirks (`disable_slot_zap_all`), and registering initial memslots, then consumes `self` in `create_irqchip(self) -> Result<KvmVm<IrqchipReady>, KvmError>`. Only `KvmVm<IrqchipReady>` exposes `create_vcpu`, and `set_memslot` / `delete_memslot` are implemented for all `S` (both boot and runtime hotplug). The compiler enforces the Linux 6.18+ ordering constraint and x86's "no `irqchip` after vCPUs" rule (`linux/arch/x86/kvm/x86.c:4474-4476`) with zero runtime branches.
- **Proof token and capability for vCPU kicking (`crates/vmm/src/kvm/kick.rs`):** Rather than assuming somebody remembered to install a signal handler globally or passing raw `pthread_t` handles around, `KickSignal::install()` returns a zero-cost proof token required by `KvmVcpu::bind_to_current_thread(self, signal: KickSignal)`. Binding returns a `!Send` `BoundVcpu` (guaranteeing its `Drop` runs on the bound thread and clears the signal target before unmapping `kvm_run`) paired with a `Clone + Send + Sync` `VcpuKicker` capability:

```rust
// (simplified) crates/vmm/src/kvm/kick.rs
/// Proof that the process-wide kick signal handler is installed.
#[derive(Debug, Clone, Copy)]
pub(crate) struct KickSignal { signum: c_int }

/// A vCPU bound to the current thread; `!Send` so the signal target stays valid.
pub(crate) struct BoundVcpu {
    vcpu: KvmVcpu,
    target: Arc<Mutex<Option<libc::pthread_t>>>,
    _not_send: PhantomData<*const ()>,
}

/// Cloneable, `Send + Sync` capability to kick one bound vCPU.
#[derive(Clone)]
pub(crate) struct VcpuKicker {
    target: Arc<Mutex<Option<libc::pthread_t>>>,
    signum: c_int,
}
```

## 5. Why vm-memory stays outside the decision layer (H3)

Our M0 survey confirmed that we still want `vm-memory 0.18` at the consumer boundary because `linux-loader 0.14` (`GuestMemoryBackend`, `linux-loader-0.14.0/src/loader/mod.rs:176-184`) and `virtio-queue 0.18` (`GuestMemory`, `virtio-queue-0.18.0/src/lib.rs:148-281`) bind directly to its traits. At the same time, our survey gave five strong reasons to confine `vm-memory` to a thin adapter layer and keep its types completely out of our pure decision core (refined hypothesis **H3**):

1. **Direct Kani verification friction.** When `virtio-queue 0.18` wrote its Kani proofs (`virtio-queue-0.18.0/src/queue/verification.rs:327-367`), it had to hand-write `StubRegion` and `SingleRegionGuestMemory` to bypass `GuestMemoryMmap`: `binary_search` loops required unwinding, and `GuestMemoryBackend::check_range`'s default `get_slices().all(...)` iterator prevented Kani from proving termination.
2. **Breaking churn across 0.x releases.** `vm-memory` made breaking trait changes in 0.16, 0.17, and 0.18 (`vm-memory-0.18.0/CHANGELOG.md:3-88`), including renaming `GuestMemory` to `GuestMemoryBackend` and introducing a new `GuestMemory` trait with overlapping method names (`vm-memory-0.18.0/src/iommu.rs:1421-1422`).
3. **Dirty-tracking and safety footguns.** `ReadVolatile` marks the whole slice dirty on error (`vm-memory-0.18.0/src/io.rs:227-251`, banned by Firecracker in `firecracker/src/vmm/clippy.toml:9-20`); `copy_slice` falls back to non-volatile `copy_nonoverlapping` above 8 bytes (`vm-memory-0.18.0/src/volatile_memory.rs:1402-1420`); `AtomicBitmap` performs per-bit `SeqCst` updates (`vm-memory-0.18.0/src/bitmap/backend/atomic_bitmap.rs:85-95`); and `IommuMemory` writes dirty bits into an IOVA-indexed bitmap tailored to vhost-user (`vm-memory-0.18.0/src/iommu.rs:599-602`).
4. **Missing VMM state.** `MmapRegion` and `GuestRegionCollection` do not carry KVM slot IDs, region kinds, DMA pin counts, or replayable transaction records (`vm-memory-0.18.0/DESIGN.md:11-17`).
5. **Simple data and bounded control flow.** Keeping our own pure decision layer (`primitive` + future `memory` pure core) free of `vm-memory` types keeps its data structures small and its control flow simple enough for both property tests today and symbolic/deductive Rust verifiers tomorrow.

## Takeaways

- Separating pure immutable decision logic from thin OS/KVM effects prepares the codebase for formal verification before picking a specific verifier.
- `crates/primitive` already puts this into practice: sealed `Address`/`Id` traits, closed non-empty `AddrRange`, and immutable `RangeLedger`/`IdLedger` whose Serde deserialization validates via `replay`.
- At the KVM boundary, ZST typestate (`KvmVm<NoIrqchip>` -> `KvmVm<IrqchipReady>`) and proof/capability tokens (`KickSignal`, `!Send` `BoundVcpu`, `VcpuKicker`) turn ordering and safety rules into compile-time guarantees.
- `vm-memory 0.18` is confined to a thin trait-adapter boundary so its `0.x` churn, `ReadVolatile`/`AtomicBitmap` pitfalls, and Kani iterator friction never leak into our decision core.

## References

- Dragonball Evolved docs and code: `AGENTS.md`, `docs/scope.md`, `crates/primitive/src/{address.rs,gpa.rs,id.rs,range.rs,range_ledger.rs,id_ledger.rs}`, `crates/memory`, `crates/vmm/src/kvm/{vm.rs,kick.rs}`
- `vm-memory` / `linux-loader` / `virtio-queue`: `vm-memory-0.18.0/DESIGN.md:11-17,138-141`, `vm-memory-0.18.0/CHANGELOG.md:3-88`, `vm-memory-0.18.0/src/region.rs:52-55`, `vm-memory-0.18.0/src/io.rs:227-251`, `vm-memory-0.18.0/src/volatile_memory.rs:1402-1420`, `vm-memory-0.18.0/src/bitmap/backend/atomic_bitmap.rs:85-95`, `vm-memory-0.18.0/src/iommu.rs:599-602,1421-1422`, `linux-loader-0.14.0/src/loader/mod.rs:176-184`, `virtio-queue-0.18.0/src/lib.rs:148-281`, `virtio-queue-0.18.0/src/queue/verification.rs:327-367`
- Reference VMMs & Linux: `firecracker/src/vmm/clippy.toml:9-20`, `linux/arch/x86/kvm/x86.c:4474-4476`
