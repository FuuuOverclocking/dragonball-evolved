//! Minimal userspace dirty-page bitmap with a dynamic atomic enable switch.
//!
//! This module provides the userspace dirty-marking target used by `ViewGuard::write` and
//! `GuestWriteLease::finish`. The full dynamic-enable concurrency boundary against live-migration
//! full scans will be specified in TLA+ before live migration lands.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::pow2::Pow2;

/// Atomic per-region dirty-page bitmap indexed by host page.
///
/// Writers read the live atomic `enabled` flag on every [`Self::mark`] call rather than caching it
/// at lease construction time, keeping the interface compatible with runtime precopy activation.
#[derive(Debug)]
pub struct DirtyBitmap {
    enabled: AtomicBool,
    page_shift: u32,
    page_count: usize,
    words: Box<[AtomicU64]>,
}

impl DirtyBitmap {
    /// Creates a cleared, disabled dirty bitmap covering `len` bytes at `page_size` granularity.
    pub fn new(len: u64, page_size: Pow2) -> Self {
        let page_shift = page_size.get().trailing_zeros();
        let page_count_u64 = len.div_ceil(page_size.get());
        let page_count =
            usize::try_from(page_count_u64).expect("dirty bitmap page count fits in usize");
        let word_count = page_count.div_ceil(64);
        let words = (0..word_count).map(|_| AtomicU64::new(0)).collect();
        Self {
            enabled: AtomicBool::new(false),
            page_shift,
            page_count,
            words,
        }
    }

    /// Enables dirty-page recording.
    pub fn enable(&self) {
        self.enabled.store(true, Ordering::Release);
    }

    /// Disables dirty-page recording.
    pub fn disable(&self) {
        self.enabled.store(false, Ordering::Release);
    }

    /// Returns whether dirty-page recording is currently enabled.
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    /// Returns the total number of pages tracked by this bitmap.
    pub const fn page_count(&self) -> usize {
        self.page_count
    }

    /// Returns the number of 64-bit words backing this bitmap.
    pub fn word_count(&self) -> usize {
        self.words.len()
    }

    /// Marks every page overlapping `[offset, offset + len)` dirty if tracking is enabled.
    ///
    /// No-op when `len == 0`, when tracking is disabled, or when `offset` is past the tracked
    /// region.
    pub fn mark(&self, offset: u64, len: usize) {
        if len == 0 || self.page_count == 0 || !self.enabled.load(Ordering::Acquire) {
            return;
        }
        let end = offset.saturating_add(len as u64);
        if end <= offset {
            return;
        }
        let first_page_u64 = offset >> self.page_shift;
        if first_page_u64 >= self.page_count as u64 {
            return;
        }
        let first_page = first_page_u64 as usize;
        let last_page = (((end - 1) >> self.page_shift) as usize).min(self.page_count - 1);

        let first_word = first_page / 64;
        let last_word = last_page / 64;

        for word_idx in first_word..=last_word {
            let start_bit = if word_idx == first_word {
                first_page % 64
            } else {
                0
            };
            let end_bit = if word_idx == last_word {
                last_page % 64
            } else {
                63
            };
            let bits = end_bit - start_bit + 1;
            let mask = if bits == 64 {
                u64::MAX
            } else {
                ((1_u64 << bits) - 1) << start_bit
            };
            self.words[word_idx].fetch_or(mask, Ordering::Release);
        }
    }

    /// Atomically reads and clears all dirty words.
    pub fn take(&self) -> Vec<u64> {
        self.words
            .iter()
            .map(|word| word.swap(0, Ordering::AcqRel))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::DirtyBitmap;
    use crate::pow2::Pow2;

    #[test]
    fn disabled_mark_is_noop_and_take_clears_cross_word_bits() {
        let page = Pow2::new(4096).unwrap();
        let bm = DirtyBitmap::new(200 * 4096, page);
        assert!(!bm.is_enabled());
        assert_eq!(bm.page_count(), 200);
        assert_eq!(bm.word_count(), 4);

        // Disabled mark must be a no-op.
        bm.mark(0, 8192);
        assert_eq!(bm.take(), vec![0, 0, 0, 0]);

        bm.enable();
        assert!(bm.is_enabled());

        // Mark a range crossing word 0 -> full word 1 -> partial word 2:
        // pages 62..=129 (from byte 62*4096 + 100 to byte 129*4096 + 10).
        let start = 62 * 4096 + 100;
        let end = 129 * 4096 + 10;
        bm.mark(start, (end - start) as usize);

        let taken = bm.take();
        assert_eq!(taken[0], (1_u64 << 62) | (1_u64 << 63));
        assert_eq!(taken[1], u64::MAX);
        assert_eq!(taken[2], 0b11);
        assert_eq!(taken[3], 0);

        // Second take observes cleared bitmap.
        assert_eq!(bm.take(), vec![0, 0, 0, 0]);

        // Disabling stops subsequent marks.
        bm.disable();
        bm.mark(0, 4096);
        assert_eq!(bm.take(), vec![0, 0, 0, 0]);
    }
}
