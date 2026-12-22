//! `vm-memory` view of guest memory for `virtio-queue`.

use vm_memory::bitmap::{Bitmap, BitmapSlice, WithBitmapSlice};
use vm_memory::guest_memory::{GuestMemorySliceIterator, Result};
use vm_memory::{
    GuestAddress, GuestMemory, GuestMemoryError, GuestMemoryMmap, Permissions, VolatileSlice,
};

use crate::dirty::DirtyBitmap;
use crate::view::ViewGuard;

/// Guest memory as `virtio-queue` accesses it: for the small structures of a virtqueue, and only
/// for as long as the [`ViewGuard`] lives. Data buffers take leases instead.
#[derive(Debug, Clone, Copy)]
pub struct ShortView<'a, 'r> {
    guard: &'a ViewGuard<'r>,
}

impl<'r> ViewGuard<'r> {
    /// Returns a view for `virtio-queue`.
    pub fn short_view(&self) -> ShortView<'_, 'r> {
        ShortView { guard: self }
    }
}

/// Marks the pages that a [`VolatileSlice`] writes to as dirty.
#[derive(Debug, Clone, Copy)]
pub struct DirtySlice<'r> {
    bitmap: Option<&'r DirtyBitmap>,
    /// Where the slice starts in the region that `bitmap` is for.
    start: u64,
}

impl<'r> WithBitmapSlice<'_> for DirtySlice<'r> {
    type S = DirtySlice<'r>;
}

impl BitmapSlice for DirtySlice<'_> {}

impl Bitmap for DirtySlice<'_> {
    fn mark_dirty(&self, offset: usize, len: usize) {
        if let Some(bitmap) = self.bitmap {
            bitmap.mark(self.start + offset as u64, len);
        }
    }

    /// Always false: a [`DirtyBitmap`] is only read by taking all of it, and `vm-memory` does not
    /// need the answer.
    fn dirty_at(&self, _offset: usize) -> bool {
        false
    }

    fn slice_at(&self, offset: usize) -> Self {
        Self {
            bitmap: self.bitmap,
            start: self.start + offset as u64,
        }
    }
}

impl<'r> GuestMemory for ShortView<'_, 'r> {
    /// There is none, see [`GuestMemory::physical_memory`].
    type PhysicalMemory = GuestMemoryMmap<()>;
    type Bitmap = DirtySlice<'r>;

    fn check_range(&self, addr: GuestAddress, count: usize, access: Permissions) -> bool {
        self.guard
            .resolve_range(addr.0.into(), count, access.has_write())
            .is_ok()
    }

    fn get_slices<'s>(
        &'s self,
        addr: GuestAddress,
        count: usize,
        access: Permissions,
    ) -> Result<impl GuestMemorySliceIterator<'s, DirtySlice<'r>>> {
        let pieces = self
            .guard
            .resolve_range(addr.0.into(), count, access.has_write())
            .map_err(|_| GuestMemoryError::InvalidGuestAddress(addr))?;
        Ok(Slices(pieces.into_iter().map(|piece| {
            let bitmap = DirtySlice {
                bitmap: piece.region.dirty.as_deref(),
                start: piece.region_offset,
            };
            // SAFETY: `piece` lies in a mapped, plugged region of the snapshot, which stays valid
            // while the guard behind `self` is borrowed. The VMM accesses guest memory only
            // through raw pointers and volatile accesses.
            Ok(unsafe { VolatileSlice::with_bitmap(piece.ptr.as_ptr(), piece.len, bitmap, None) })
        })))
    }
}

struct Slices<I>(I);

impl<I: Iterator> Iterator for Slices<I> {
    type Item = I::Item;

    fn next(&mut self) -> Option<I::Item> {
        self.0.next()
    }
}

impl<I: std::iter::FusedIterator> std::iter::FusedIterator for Slices<I> {}

impl<'s, 'r, I> GuestMemorySliceIterator<'s, DirtySlice<'r>> for Slices<I> where
    I: std::iter::FusedIterator<Item = Result<VolatileSlice<'s, DirtySlice<'r>>>>
{
}
