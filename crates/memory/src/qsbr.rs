//! Production QSBR (Quiescent-State Based Reclamation) domain with typestate readers.
//!
//! # Architecture
//!
//! - Every participating thread (vCPU threads and in-process device workers) registers once to
//!   obtain an offline [`QsbrReader`], transitions to [`OnlineReader`] while accessing views,
//!   reports quiescent points at event-loop boundaries via [`OnlineReader::quiescent`], and goes
//!   [`OnlineReader::offline`] before blocking (`KVM_RUN`, `epoll`, `io_uring` wait, sleep).
//! - The single control-plane writer (`vmm-main`) never blocks waiting for readers: it publishes a
//!   new snapshot (`AtomicPtr::swap(..., Ordering::AcqRel)`), calls [`QsbrDomain::start_grace`],
//!   and polls [`QsbrDomain::poll`] asynchronously until it receives an unforgeable
//!   [`GracePeriodPassed`] proof token.
//!
//! # Memory-Ordering Proof (C++20 / Rust Atomic Memory Model)
//!
//! Let the writer publish a new pointer `next` via `cell.swap(next, AcqRel)` (W1), then call
//! [`QsbrDomain::start_grace`]:
//! - W2: `target = global.fetch_add(1, SeqCst) + 1`
//! - W3: `fence(SeqCst)`
//!
//! and later calls [`QsbrDomain::poll`] for each slot:
//! - W4: `v = slot.epoch.load(Acquire)` (passes when `v == 0 || v >= target`).
//!
//! Each reader runs:
//! - [`QsbrReader::online`]:
//!   - ON1: `g = global.load(Acquire)`
//!   - ON2: `slot.epoch.store(g, Release)`
//!   - ON3: `fence(SeqCst)`
//! - Read critical section:
//!   - CS: `ptr = cell.load(Acquire)` followed by reads/writes `A` through `ptr` (and optional
//!     `LeaseCounter::fetch_add(1, Relaxed)`).
//! - [`OnlineReader::quiescent`]:
//!   - QS1: `g = global.load(Acquire)`
//!   - QS2: `slot.epoch.store(g, Release)`
//! - [`OnlineReader::offline`]:
//!   - OFF: `slot.epoch.store(0, Release)`
//!
//! Three proof obligations guarantee reclamation safety (no use-after-free of snapshots, no missed
//! short-reader writes before hole punching, and no missed lease increments before draining):
//!
//! 1. **Reclamation / happens-before direction:** Suppose a reader observes the old pointer at CS
//!    and performs accesses `A` before exiting via QS2 (`Release`) or OFF (`Release`). When W4
//!    (`Acquire`) observes `v == 0` or `v >= target`, by points (2) and (3) below that value cannot
//!    come from before CS; it must come from QS2, OFF, or a subsequent `online()` ON2 (`Release`)
//!    after OFF (including after slot release/reuse via `claimed`'s `Release`/`Acquire` handoff).
//!    Because ON2, QS2, and OFF all use `Ordering::Release`, W4 (`Acquire`) synchronizes-with the
//!    chain and establishes `A` happens-before [`QsbrDomain::poll`] returning
//!    `Ok(GracePeriodPassed)`.
//! 2. **Visibility direction:** Any reader whose `slot.epoch` reaches `>= target` must have read
//!    `global >= target` at ON1 or QS1 (`Acquire`), which synchronizes-with W2 (`fetch_add(SeqCst)`
//!    or a later increment in `global`'s release sequence). Since W1 (`cell.swap`) is
//!    sequenced-before W2 and ON1/QS1 is sequenced-before every subsequent CS (`cell.load`), W1
//!    happens-before CS, so CS cannot observe the old pointer.
//! 3. **Dekker race (`online()` vs `start_grace()`/`poll()`):** Suppose an offline reader calls
//!    `online()` concurrently with W1-W4, observes `g < target` at ON1, and reads the old pointer
//!    at CS. Both W3 and ON3 are `fence(SeqCst)` operations totally ordered in `S`:
//!    - If `ON3 <_S W3`: ON2 (`epoch.store(g)`) is sequenced-before ON3, `ON3 <_S W3`, and W3 is
//!      sequenced-before W4 (`epoch.load(Acquire)`). Therefore W4 cannot observe the pre-ON2 value
//!      `0`; it must observe `g < target` (reporting the slot as lagging) or a later `Release`
//!      store after CS (case 1).
//!    - If `W3 <_S ON3`: W1 (`cell.swap(next)`) is sequenced-before W3, `W3 <_S ON3`, and ON3 is
//!      sequenced-before CS (`cell.load(Acquire)`). Therefore CS must observe `next` or a later
//!      pointer, contradicting the assumption that CS read the old pointer.
//!
//! # Future Optimization Note
//!
//! The `fence(SeqCst)` in [`QsbrReader::online`] sits on the cold transition out of blocking calls
//! and is already absent from the hot [`OnlineReader::quiescent`] path. If profiling ever shows
//! `online()` fence overhead on ARM64 or high-frequency wakeups, ON3 and W3 can be replaced by
//! Linux `membarrier(MEMBARRIER_CMD_PRIVATE_EXPEDITED)` on the writer side with a compiler barrier
//! on the reader side, preserving the identical Dekker invariant.

use std::marker::PhantomData;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering, fence};

/// Cache-line padded per-reader slot (128-byte aligned to avoid false sharing even with adjacent
/// line prefetchers).
///
/// `epoch == 0` denotes an unclaimed or offline reader; any non-zero value is the global epoch
/// observed when the reader entered [`OnlineReader`] or last reported [`OnlineReader::quiescent`].
#[repr(align(128))]
#[derive(Debug)]
struct Slot {
    epoch: AtomicU64,
    claimed: AtomicBool,
}

impl Slot {
    fn new() -> Self {
        Self {
            epoch: AtomicU64::new(0),
            claimed: AtomicBool::new(false),
        }
    }
}

/// Errors returned by [`QsbrDomain::register`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum QsbrError {
    #[error("QSBR reader slot table exhausted (capacity {capacity})")]
    Exhausted { capacity: usize },
}

/// Slot indices of online readers still lagging behind a grace period's target epoch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lagging(pub Vec<usize>);

/// Handle representing an in-flight QSBR grace period started by [`QsbrDomain::start_grace`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GraceTicket {
    target: u64,
}

impl GraceTicket {
    /// Returns the target epoch that all online readers must reach or leave.
    pub const fn target(&self) -> u64 {
        self.target
    }
}

/// Unforgeable proof token produced by [`QsbrDomain::poll`] once every reader has observed the
/// target epoch or gone offline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GracePeriodPassed {
    target: u64,
}

impl GracePeriodPassed {
    /// Returns the target epoch proven by this token.
    pub const fn target(&self) -> u64 {
        self.target
    }
}

/// Shared QSBR coordinator with a fixed upper bound on concurrently registered reader threads.
#[derive(Debug)]
pub struct QsbrDomain {
    global: AtomicU64,
    slots: Box<[Slot]>,
}

impl QsbrDomain {
    /// Creates a new QSBR domain supporting up to `max_readers` concurrent reader registrations.
    ///
    /// # Panics
    ///
    /// Panics if `max_readers == 0`.
    pub fn new(max_readers: usize) -> Self {
        assert!(max_readers > 0, "QsbrDomain requires at least one slot");
        let slots = (0..max_readers).map(|_| Slot::new()).collect();
        Self {
            global: AtomicU64::new(1),
            slots,
        }
    }

    /// Returns the maximum number of concurrently registered readers.
    pub fn capacity(&self) -> usize {
        self.slots.len()
    }

    /// Claims a free reader slot for the calling thread. The returned [`QsbrReader`] starts in the
    /// offline state.
    pub fn register(self: &Arc<Self>) -> Result<QsbrReader, QsbrError> {
        for (idx, slot) in self.slots.iter().enumerate() {
            if slot
                .claimed
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                debug_assert_eq!(slot.epoch.load(Ordering::Relaxed), 0);
                return Ok(QsbrReader {
                    domain: Arc::clone(self),
                    idx,
                    _not_send: PhantomData,
                });
            }
        }
        Err(QsbrError::Exhausted {
            capacity: self.slots.len(),
        })
    }

    /// Advances the global epoch and issues a [`GraceTicket`] for non-blocking polling.
    ///
    /// Callers must publish any new view snapshot (`AtomicPtr::swap(..., Ordering::AcqRel)`)
    /// **before** calling `start_grace`.
    pub fn start_grace(&self) -> GraceTicket {
        let prev = self.global.fetch_add(1, Ordering::SeqCst);
        let target = prev
            .checked_add(1)
            .expect("QSBR global epoch overflowed u64");
        fence(Ordering::SeqCst);
        GraceTicket { target }
    }

    /// Polls whether the grace period for `ticket` has completed without blocking.
    ///
    /// Returns `Ok(GracePeriodPassed)` when every slot is offline (`0`) or at `epoch >= target`,
    /// or `Err(Lagging)` listing the slot indices of online readers still behind `target`.
    pub fn poll(&self, ticket: &GraceTicket) -> Result<GracePeriodPassed, Lagging> {
        let mut lagging = Vec::new();
        for (idx, slot) in self.slots.iter().enumerate() {
            let epoch = slot.epoch.load(Ordering::Acquire);
            if epoch != 0 && epoch < ticket.target {
                lagging.push(idx);
            }
        }
        if lagging.is_empty() {
            Ok(GracePeriodPassed {
                target: ticket.target,
            })
        } else {
            Err(Lagging(lagging))
        }
    }
}

/// Offline per-thread QSBR handle (`!Send + !Sync`).
///
/// While offline, this thread never stalls grace periods and cannot open a `ViewGuard`. Transition
/// to [`OnlineReader`] via [`Self::online`] before accessing guest memory views.
#[derive(Debug)]
pub struct QsbrReader {
    domain: Arc<QsbrDomain>,
    idx: usize,
    _not_send: PhantomData<*const ()>,
}

impl QsbrReader {
    /// Returns the slot index assigned to this reader (used in watchdog diagnostics).
    pub const fn index(&self) -> usize {
        self.idx
    }

    /// Transitions this reader to the online state at the current global epoch.
    pub fn online(self) -> OnlineReader {
        let g = self.domain.global.load(Ordering::Acquire);
        self.domain.slots[self.idx]
            .epoch
            .store(g, Ordering::Release);
        fence(Ordering::SeqCst);
        OnlineReader { reader: Some(self) }
    }
}

impl Drop for QsbrReader {
    fn drop(&mut self) {
        // Offline invariant guarantees `epoch == 0` with `Release` visibility before releasing the
        // slot. Releasing `claimed` with `Release` pairs with `register`'s `Acquire` CAS.
        debug_assert_eq!(self.domain.slots[self.idx].epoch.load(Ordering::Relaxed), 0);
        self.domain.slots[self.idx]
            .claimed
            .store(false, Ordering::Release);
    }
}

/// Online per-thread QSBR handle (`!Send + !Sync`).
///
/// While online, this thread may open short-lived [`crate::ViewGuard`]s, must report quiescent
/// points at event-loop boundaries via [`Self::quiescent`], and must transition back to
/// [`QsbrReader`] via [`Self::offline`] before any blocking operation.
#[derive(Debug)]
pub struct OnlineReader {
    reader: Option<QsbrReader>,
}

impl OnlineReader {
    fn inner(&self) -> &QsbrReader {
        self.reader
            .as_ref()
            .expect("OnlineReader holds QsbrReader until offline or drop")
    }

    /// Returns the slot index assigned to this reader.
    pub fn index(&self) -> usize {
        self.inner().index()
    }

    /// Reports a quiescent state: declares that this thread holds no references to any snapshot
    /// loaded before this call.
    ///
    /// Taking `&mut self` statically prevents calling `quiescent()` while a `ViewGuard<'r>`
    /// borrowed from this reader is still alive.
    pub fn quiescent(&mut self) {
        let reader = self.inner();
        let g = reader.domain.global.load(Ordering::Acquire);
        reader.domain.slots[reader.idx]
            .epoch
            .store(g, Ordering::Release);
    }

    /// Transitions this reader back to the offline state so it will not stall grace periods while
    /// blocked.
    pub fn offline(mut self) -> QsbrReader {
        let reader = self
            .reader
            .take()
            .expect("OnlineReader holds QsbrReader until offline or drop");
        reader.domain.slots[reader.idx]
            .epoch
            .store(0, Ordering::Release);
        reader
    }
}

impl Drop for OnlineReader {
    fn drop(&mut self) {
        if let Some(reader) = self.reader.take() {
            reader.domain.slots[reader.idx]
                .epoch
                .store(0, Ordering::Release);
            drop(reader);
        }
    }
}
