//! Fine-grained region/block leases for long-lived guest memory I/O.
//!
//! # Ordering Invariants
//!
//! - **Retire barrier order (`QSBRLeaseOrderedObs`):** [`observe_leases_drained`] requires a
//!   [`GracePeriodPassed`] proof token. Observing zero leases before the QSBR grace period finishes
//!   is unsound because an online reader holding a stale snapshot can still acquire a new lease
//!   (verified by `SplitEarly.cfg` vs `SplitOrdered.cfg` in `docs/specs/q5/`).
//! - **Write completion order (I5):** [`GuestWriteLease`] always marks the live
//!   [`DirtyBitmap`] **before** dropping its lease tokens so that `Pause`/precopy draining all
//!   in-flight I/O never harvests a bitmap before the last write's dirty bits become visible.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::marker::PhantomData;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use primitive::Gpa;

use crate::dirty::DirtyBitmap;
use crate::id::RegionId;
use crate::qsbr::GracePeriodPassed;

/// Reference-counted in-flight lease counter for a single retirable region or `virtio-mem` block.
///
/// Wrapped behind a dedicated type so a future performance pass can switch to per-worker padded
/// sharded counters without changing callers.
#[derive(Debug, Default)]
pub struct LeaseCounter(AtomicU32);

/// Shared handle to a [`LeaseCounter`].
pub type LeaseCounterRef = Arc<LeaseCounter>;

impl LeaseCounter {
    /// Creates a zero-initialized lease counter.
    pub const fn new() -> Self {
        Self(AtomicU32::new(0))
    }

    /// Returns the current number of active leases (with `Acquire` ordering).
    pub fn count(&self) -> u32 {
        self.0.load(Ordering::Acquire)
    }

    /// Increments the counter when acquiring a [`LeaseToken`] inside an online QSBR critical
    /// section.
    ///
    /// `Relaxed` suffices here because the enclosing critical section exits via
    /// `OnlineReader::quiescent()` / `offline()` (`Release`), which synchronizes-with
    /// `QsbrDomain::poll()` (`Acquire`) strictly before [`observe_leases_drained`] loads the
    /// counter.
    pub(crate) fn acquire(&self) {
        let prev = self.0.fetch_add(1, Ordering::Relaxed);
        assert!(prev < u32::MAX, "LeaseCounter overflowed u32");
    }

    /// Decrements the counter when a [`LeaseToken`] is dropped.
    ///
    /// `Release` forms a release sequence with concurrent RMWs that synchronizes-with
    /// [`observe_leases_drained`]'s `Acquire` load of `0`, guaranteeing all guest accesses and
    /// dirty-bitmap marks under this lease happen-before the writer observes drainage.
    pub(crate) fn release(&self) {
        let prev = self.0.fetch_sub(1, Ordering::Release);
        debug_assert!(prev > 0, "LeaseCounter underflowed");
    }
}

/// Control-plane registry mapping retirable units `(region, optional block_idx)` to their
/// persistent [`LeaseCounterRef`]s across snapshot rebuilds.
#[derive(Debug, Default)]
pub struct LeaseTable {
    counters: BTreeMap<(RegionId, Option<u64>), LeaseCounterRef>,
}

impl LeaseTable {
    /// Creates an empty lease table.
    pub fn new() -> Self {
        Self {
            counters: BTreeMap::new(),
        }
    }

    /// Returns the existing [`LeaseCounterRef`] for `(region, block)` or allocates a new one.
    pub fn counter(&mut self, region: RegionId, block: Option<u64>) -> LeaseCounterRef {
        Arc::clone(
            self.counters
                .entry((region, block))
                .or_insert_with(|| Arc::new(LeaseCounter::new())),
        )
    }

    /// Looks up an existing [`LeaseCounterRef`] without allocating.
    pub fn get(&self, region: RegionId, block: Option<u64>) -> Option<LeaseCounterRef> {
        self.counters.get(&(region, block)).cloned()
    }

    /// Removes and returns the counter for `(region, block)`, if present (typically after retire
    /// completion for a permanently removed region).
    pub fn remove(&mut self, region: RegionId, block: Option<u64>) -> Option<LeaseCounterRef> {
        self.counters.remove(&(region, block))
    }
}

/// Owned increment token on a single [`LeaseCounter`]; decrements on [`Drop`].
#[derive(Debug)]
pub(crate) struct LeaseToken(LeaseCounterRef);

impl LeaseToken {
    pub(crate) fn acquire(counter: LeaseCounterRef) -> Self {
        counter.acquire();
        Self(counter)
    }
}

impl Drop for LeaseToken {
    fn drop(&mut self) {
        self.0.release();
    }
}

/// Unforgeable proof token attesting that every target [`LeaseCounter`] was observed at zero
/// strictly after a QSBR grace period completed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeasesDrained(());

/// Observes whether all target `counters` have drained to zero, requiring a [`GracePeriodPassed`]
/// proof token so callers cannot observe an unstable zero before the grace period finishes.
pub fn observe_leases_drained(
    _grace: &GracePeriodPassed,
    counters: &[LeaseCounterRef],
) -> Option<LeasesDrained> {
    if counters
        .iter()
        .all(|counter| counter.0.load(Ordering::Acquire) == 0)
    {
        Some(LeasesDrained(()))
    } else {
        None
    }
}

/// A single contiguous host-virtual memory segment resolved from a guest physical address range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawSegment {
    pub ptr: NonNull<u8>,
    pub len: usize,
    pub gpa: Gpa,
}

/// Per-segment dirty-tracking metadata aligned 1-to-1 with [`GuestWriteLease::segments`].
#[derive(Debug)]
pub(crate) struct DirtySpan {
    pub(crate) bitmap: Option<Arc<DirtyBitmap>>,
    pub(crate) region_offset: u64,
    pub(crate) len: usize,
}

/// Owned read lease for long-lived device-reads-guest I/O (`Send + Sync`, zero dirty obligation).
///
/// Non-retirable boot RAM (`Ram` / `Firmware`) acquires zero lease tokens (zero atomic
/// overhead); retirable units (`Dimm`, `Pmem`, `VirtioMem` blocks) hold deduplicated tokens until
/// this lease is dropped.
#[derive(Debug)]
pub struct GuestReadLease {
    segments: Vec<RawSegment>,
    tokens: Vec<LeaseToken>,
}

// SAFETY: `GuestReadLease` exposes only read-only raw pointers into guest memory whose virtual
// mapping lives for the VM lifetime and whose backing is protected against retirement/discard by
// `tokens`. It has no unsynchronized interior mutability; `LeaseToken` uses atomics on drop.
unsafe impl Send for GuestReadLease {}

// SAFETY: Concurrent volatile reads through shared `GuestReadLease` segments mirror concurrent
// DMA/vCPU reads and do not create mutable Rust references.
unsafe impl Sync for GuestReadLease {}

impl GuestReadLease {
    pub(crate) fn new(segments: Vec<RawSegment>, tokens: Vec<LeaseToken>) -> Self {
        Self { segments, tokens }
    }

    /// Returns the resolved host segments covered by this read lease.
    pub fn segments(&self) -> &[RawSegment] {
        &self.segments
    }

    /// Returns the total byte length across all segments.
    pub fn total_len(&self) -> usize {
        self.segments.iter().map(|s| s.len).sum()
    }

    /// Returns the number of active counted lease tokens held (zero for static-only RAM leases).
    pub fn token_count(&self) -> usize {
        self.tokens.len()
    }
}

/// Owned write lease for long-lived device-writes-guest I/O (`Send + !Sync`).
///
/// Callers MUST complete the lease with [`Self::finish`], [`Self::finish_dirty_all`], or
/// [`Self::abort_untouched`]. Dropping an uncommitted lease conservatively marks the entire leased
/// range dirty to preserve invariant I5 and triggers a `debug_assert!(std::thread::panicking())`.
#[derive(Debug)]
pub struct GuestWriteLease {
    segments: Vec<RawSegment>,
    dirty: Vec<DirtySpan>,
    committed: bool,
    // Drop order: `Drop::drop` finishes dirty-bitmap updates before Rust drops fields, so `tokens`
    // are always released strictly AFTER all dirty bits are recorded.
    tokens: Vec<LeaseToken>,
    _not_sync: PhantomData<Cell<()>>,
}

// SAFETY: Ownership of a `GuestWriteLease` can transfer across threads (e.g. into a blocking I/O
// worker or `io_uring` reactor); `!Sync` (via `PhantomData<Cell<()>>`) prevents concurrent
// completion or aliasing of the lease handle itself.
unsafe impl Send for GuestWriteLease {}

impl GuestWriteLease {
    pub(crate) fn new(
        segments: Vec<RawSegment>,
        dirty: Vec<DirtySpan>,
        tokens: Vec<LeaseToken>,
    ) -> Self {
        debug_assert_eq!(segments.len(), dirty.len());
        Self {
            segments,
            dirty,
            committed: false,
            tokens,
            _not_sync: PhantomData,
        }
    }

    /// Returns the resolved host segments covered by this write lease.
    pub fn segments(&self) -> &[RawSegment] {
        &self.segments
    }

    /// Returns the total byte length across all segments.
    pub fn total_len(&self) -> usize {
        self.segments.iter().map(|s| s.len).sum()
    }

    /// Returns the number of active counted lease tokens held (zero for static-only RAM leases).
    pub fn token_count(&self) -> usize {
        self.tokens.len()
    }

    /// Marks the exact `bytes_written` prefix dirty (checking the live dirty-tracking switch), then
    /// releases all lease tokens.
    pub fn finish(mut self, mut bytes_written: usize) {
        for span in &self.dirty {
            if bytes_written == 0 {
                break;
            }
            let take = bytes_written.min(span.len);
            if let Some(bm) = &span.bitmap {
                bm.mark(span.region_offset, take);
            }
            bytes_written -= take;
        }
        self.committed = true;
    }

    /// Marks the entire leased range dirty (e.g., on post-submission `-EIO` or `-ECANCELED` where
    /// partial writes may have occurred), then releases all lease tokens.
    pub fn finish_dirty_all(mut self) {
        self.mark_all_dirty();
        self.committed = true;
    }

    /// Releases all lease tokens without marking any pages dirty (valid only when the operation
    /// failed before passing pointers to the kernel or writing any bytes).
    pub fn abort_untouched(mut self) {
        self.committed = true;
    }

    fn mark_all_dirty(&self) {
        for span in &self.dirty {
            if let Some(bm) = &span.bitmap {
                bm.mark(span.region_offset, span.len);
            }
        }
    }
}

impl Drop for GuestWriteLease {
    fn drop(&mut self) {
        if !self.committed {
            self.mark_all_dirty();
            self.committed = true;
            debug_assert!(
                std::thread::panicking(),
                "GuestWriteLease dropped without calling finish(), finish_dirty_all(), or abort_untouched()"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::ptr::NonNull;
    use std::sync::Arc;

    use primitive::Gpa;

    use super::{
        DirtySpan, GuestWriteLease, LeaseTable, LeaseToken, RawSegment, observe_leases_drained,
    };
    use crate::dirty::DirtyBitmap;
    use crate::id::RegionId;
    use crate::pow2::Pow2;
    use crate::qsbr::QsbrDomain;

    #[test]
    fn observe_leases_drained_tracks_counter_and_write_lease_modes() {
        let domain = Arc::new(QsbrDomain::new(1));
        let ticket = domain.start_grace();
        let proof = domain.poll(&ticket).unwrap();

        let mut table = LeaseTable::new();
        let c0 = table.counter(RegionId::new(1), Some(0));
        assert!(observe_leases_drained(&proof, std::slice::from_ref(&c0)).is_some());

        let page = Pow2::new(4096).unwrap();
        let bm = Arc::new(DirtyBitmap::new(4 * 4096, page));
        bm.enable();

        let seg0 = RawSegment {
            ptr: NonNull::dangling(),
            len: 4096,
            gpa: Gpa::new(0),
        };
        let seg1 = RawSegment {
            ptr: NonNull::dangling(),
            len: 2 * 4096,
            gpa: Gpa::new(4096),
        };

        // 1. finish(5000) marks page 0 (full seg0) and page 1 (first 904 bytes of seg1), not page 2.
        let lease = GuestWriteLease::new(
            vec![seg0, seg1],
            vec![
                DirtySpan {
                    bitmap: Some(Arc::clone(&bm)),
                    region_offset: 0,
                    len: 4096,
                },
                DirtySpan {
                    bitmap: Some(Arc::clone(&bm)),
                    region_offset: 4096,
                    len: 2 * 4096,
                },
            ],
            vec![LeaseToken::acquire(Arc::clone(&c0))],
        );
        assert_eq!(c0.count(), 1);
        assert!(observe_leases_drained(&proof, std::slice::from_ref(&c0)).is_none());

        lease.finish(5000);
        assert_eq!(c0.count(), 0);
        assert!(observe_leases_drained(&proof, std::slice::from_ref(&c0)).is_some());
        assert_eq!(bm.take(), vec![0b011]);

        // 2. abort_untouched marks 0 bytes and drops counter.
        let lease = GuestWriteLease::new(
            vec![seg0],
            vec![DirtySpan {
                bitmap: Some(Arc::clone(&bm)),
                region_offset: 0,
                len: 4096,
            }],
            vec![LeaseToken::acquire(Arc::clone(&c0))],
        );
        lease.abort_untouched();
        assert_eq!(c0.count(), 0);
        assert_eq!(bm.take(), vec![0]);

        // 3. finish_dirty_all marks entire range.
        let lease = GuestWriteLease::new(
            vec![seg1],
            vec![DirtySpan {
                bitmap: Some(Arc::clone(&bm)),
                region_offset: 4096,
                len: 2 * 4096,
            }],
            vec![LeaseToken::acquire(Arc::clone(&c0))],
        );
        lease.finish_dirty_all();
        assert_eq!(c0.count(), 0);
        assert_eq!(bm.take(), vec![0b110]);

        // 4. Unwinding with an uncommitted lease conservatively marks the full range dirty and
        //    still releases the lease counter.
        let lease = GuestWriteLease::new(
            vec![seg1],
            vec![DirtySpan {
                bitmap: Some(Arc::clone(&bm)),
                region_offset: 4096,
                len: 2 * 4096,
            }],
            vec![LeaseToken::acquire(Arc::clone(&c0))],
        );
        let res = catch_unwind(AssertUnwindSafe(move || {
            let _held = lease;
            panic!("simulated worker panic");
        }));
        assert!(res.is_err());
        assert_eq!(c0.count(), 0);
        assert_eq!(bm.take(), vec![0b110]);
    }
}
