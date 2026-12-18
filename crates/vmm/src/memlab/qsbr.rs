//! Minimal QSBR (Quiescent-State Based Reclamation) prototype for `memlab` S3 experiments.
//!
//! This is a testbed-only prototype: all atomic operations use `Ordering::SeqCst` for simplicity
//! and unambiguous correctness. The production implementation lives in `crates/memory` with
//! relaxed/acquire-release memory-ordering proofs.

use std::marker::PhantomData;
use std::sync::atomic;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Cache-line padded reader slot.
///
/// `epoch == 0` means the reader is offline; any non-zero value is the global epoch observed at
/// the reader's last `online()` or `quiescent()` call.
#[repr(align(128))]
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

/// Shared QSBR coordinator with a fixed upper bound on registered reader threads.
pub(super) struct Qsbr {
    global: AtomicU64,
    slots: Box<[Slot]>,
}

impl Qsbr {
    pub(super) fn new(max_readers: usize) -> Self {
        assert!(max_readers > 0);
        let slots = (0..max_readers).map(|_| Slot::new()).collect();
        Self {
            global: AtomicU64::new(1),
            slots,
        }
    }

    /// Claims a free slot for the calling thread; the returned reader starts offline.
    pub(super) fn register(&self) -> QsbrReader<'_> {
        for (idx, slot) in self.slots.iter().enumerate() {
            if slot
                .claimed
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                slot.epoch.store(0, Ordering::SeqCst);
                return QsbrReader {
                    qsbr: self,
                    idx,
                    _not_send: PhantomData,
                };
            }
        }
        panic!(
            "QSBR reader slot table exhausted (capacity {})",
            self.slots.len()
        );
    }

    /// Starts a new grace period and returns the target epoch (`global` after increment).
    pub(super) fn advance(&self) -> u64 {
        self.global.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Returns `Ok(())` once every claimed slot is offline (`0`) or at `epoch >= target`.
    ///
    /// Returns `Err(lagging)` listing the slot indices that are still online with `epoch < target`.
    pub(super) fn poll(&self, target: u64) -> Result<(), Vec<usize>> {
        let mut lagging = Vec::new();
        for (idx, slot) in self.slots.iter().enumerate() {
            if !slot.claimed.load(Ordering::SeqCst) {
                continue;
            }
            let epoch = slot.epoch.load(Ordering::SeqCst);
            if epoch != 0 && epoch < target {
                lagging.push(idx);
            }
        }
        if lagging.is_empty() {
            Ok(())
        } else {
            Err(lagging)
        }
    }
}

/// Per-thread QSBR participant handle; `!Send + !Sync` so it stays on its registering thread.
pub(super) struct QsbrReader<'a> {
    qsbr: &'a Qsbr,
    idx: usize,
    _not_send: PhantomData<*const ()>,
}

impl QsbrReader<'_> {
    pub(super) fn index(&self) -> usize {
        self.idx
    }

    /// Marks the reader online at the current global epoch.
    pub(super) fn online(&self) {
        let g = self.qsbr.global.load(Ordering::SeqCst);
        self.qsbr.slots[self.idx].epoch.store(g, Ordering::SeqCst);
        atomic::fence(Ordering::SeqCst);
    }

    /// Marks the reader offline. Caller must not hold any view reference across this call.
    pub(super) fn offline(&self) {
        self.qsbr.slots[self.idx].epoch.store(0, Ordering::SeqCst);
    }

    /// Reports a quiescent point. Caller must not hold any view reference obtained before this.
    pub(super) fn quiescent(&self) {
        let g = self.qsbr.global.load(Ordering::SeqCst);
        self.qsbr.slots[self.idx].epoch.store(g, Ordering::SeqCst);
    }
}

impl Drop for QsbrReader<'_> {
    fn drop(&mut self) {
        self.offline();
        self.qsbr.slots[self.idx]
            .claimed
            .store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::Qsbr;

    #[test]
    fn poll_succeeds_when_all_readers_offline() {
        let qsbr = Qsbr::new(4);
        let _r0 = qsbr.register();
        let _r1 = qsbr.register();
        let target = qsbr.advance();
        assert_eq!(qsbr.poll(target), Ok(()));
    }

    #[test]
    fn poll_reports_lagging_online_reader_until_quiescent() {
        let qsbr = Qsbr::new(4);
        let r0 = qsbr.register();
        let r1 = qsbr.register();
        r0.online();
        r1.online();

        let target = qsbr.advance();
        assert_eq!(qsbr.poll(target), Err(vec![r0.index(), r1.index()]));

        r0.quiescent();
        assert_eq!(qsbr.poll(target), Err(vec![r1.index()]));

        r1.quiescent();
        assert_eq!(qsbr.poll(target), Ok(()));
    }

    #[test]
    fn dropped_slot_can_be_reclaimed() {
        let qsbr = Qsbr::new(1);
        let r0 = qsbr.register();
        let first_idx = r0.index();
        r0.online();
        let target = qsbr.advance();
        assert_eq!(qsbr.poll(target), Err(vec![first_idx]));

        drop(r0);
        assert_eq!(qsbr.poll(target), Ok(()));

        let r1 = qsbr.register();
        assert_eq!(r1.index(), first_idx);
        assert_eq!(qsbr.poll(target), Ok(()));
    }
}
