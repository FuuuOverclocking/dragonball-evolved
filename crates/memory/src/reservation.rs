//! Contiguous VM-lifetime `PROT_NONE` virtual address reservation (`HVA = base + GPA`).

use std::ptr;
use std::ptr::NonNull;

use primitive::{Gpa, GpaRange};
use rustix::fd::BorrowedFd;
use rustix::mm;
use rustix::mm::{MapFlags, ProtFlags};

use crate::backing;
use crate::backing::ShellError;

/// Virtual base alignment (1 GiB) so the low 30 bits of every HVA equal the low 30 bits of its
/// GPA, preserving both 2 MiB and 1 GiB hugepage alignment eligibility.
const RESERVATION_ALIGN: usize = 1 << 30;

/// Contiguous `PROT_NONE` virtual address reservation held for the entire lifetime of a VM.
///
/// Sub-ranges are populated via `MAP_SHARED | MAP_FIXED` and, for non-RAM device mappings that
/// leave the VM, returned to `PROT_NONE` via [`Self::restore_none`] without ever creating a VA
/// hole. The single runtime `munmap` occurs in [`Drop`] after all HVA holders have been drained.
#[derive(Debug)]
pub struct Reservation {
    base: NonNull<u8>,
    len: usize,
}

// SAFETY: `Reservation` owns a process-wide virtual address mapping whose `base` and `len` are
// immutable until `Drop`. Moving ownership across threads does not invalidate the mapping.
unsafe impl Send for Reservation {}

// SAFETY: Shared references only allow computing HVAs or invoking `unsafe` fixed-mapping helpers
// whose callers enforce synchronization; `Reservation` itself has no unsynchronized interior state.
unsafe impl Sync for Reservation {}

#[expect(
    clippy::len_without_is_empty,
    reason = "Reservation length is always non-zero"
)]
impl Reservation {
    /// Reserves `[0, gpa_limit)` in virtual address space at a 1 GiB-aligned base address.
    ///
    /// Over-reserves by 1 GiB with `PROT_NONE | MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE` and
    /// immediately trims the unaligned head and tail at construction time (the only non-`Drop`
    /// `munmap`).
    pub fn new(gpa_limit: u64) -> Result<Self, ShellError> {
        if gpa_limit == 0 {
            return Err(ShellError::ZeroSized);
        }
        let page = backing::host_page_size();
        if !page.is_aligned(gpa_limit) {
            return Err(ShellError::Unaligned {
                what: "gpa_limit",
                value: gpa_limit,
                align: page.get(),
            });
        }
        let len = usize::try_from(gpa_limit).map_err(|_| ShellError::SizeOverflow {
            what: "gpa_limit",
            value: gpa_limit,
        })?;
        let page_usize = usize::try_from(page.get()).map_err(|_| ShellError::SizeOverflow {
            what: "host_page_size",
            value: page.get(),
        })?;
        if !RESERVATION_ALIGN.is_multiple_of(page_usize) {
            return Err(ShellError::Unsupported(
                "host page size exceeds 1 GiB reservation alignment",
            ));
        }

        let alloc_len = len
            .checked_add(RESERVATION_ALIGN)
            .ok_or(ShellError::SizeOverflow {
                what: "reservation over-allocation",
                value: gpa_limit,
            })?;

        // SAFETY: Anonymous `PROT_NONE` reservation with null hint and non-zero `alloc_len`.
        let raw = unsafe {
            mm::mmap_anonymous(
                ptr::null_mut(),
                alloc_len,
                ProtFlags::empty(),
                MapFlags::PRIVATE | MapFlags::NORESERVE,
            )
        }
        .map_err(|source| ShellError::Io {
            op: "mmap_anonymous(reservation)",
            source,
        })?;

        let raw_addr = raw as usize;
        let rem = raw_addr & (RESERVATION_ALIGN - 1);
        let head_len = if rem == 0 { 0 } else { RESERVATION_ALIGN - rem };
        let tail_len = RESERVATION_ALIGN - head_len;

        // SAFETY: `head_len < RESERVATION_ALIGN`, so `head_len + len <= alloc_len`, keeping
        // `aligned_ptr` strictly inside the newly mapped region with original provenance.
        let aligned_ptr = unsafe { raw.cast::<u8>().add(head_len) };
        debug_assert_eq!((aligned_ptr as usize) & (RESERVATION_ALIGN - 1), 0);

        if head_len > 0 {
            // SAFETY: `[raw, raw + head_len)` is a page-aligned prefix of the anonymous mapping we
            // just created and has never been exposed to any caller.
            if let Err(source) = unsafe { mm::munmap(raw, head_len) } {
                // SAFETY: Best-effort rollback of the entire initial allocation.
                let _ = unsafe { mm::munmap(raw, alloc_len) };
                return Err(ShellError::Io {
                    op: "munmap(reservation head)",
                    source,
                });
            }
        }

        if tail_len > 0 {
            // SAFETY: `aligned_ptr + len` is page-aligned and `[aligned_ptr + len, raw + alloc_len)`
            // has exact length `tail_len` and has never been exposed.
            let tail_ptr = unsafe { aligned_ptr.add(len) };
            // SAFETY: Unmaps only the unused trailing pages of this newly created mapping.
            if let Err(source) = unsafe { mm::munmap(tail_ptr.cast(), tail_len) } {
                // SAFETY: Best-effort rollback of the remaining `[aligned_ptr, raw + alloc_len)`.
                let _ = unsafe { mm::munmap(aligned_ptr.cast(), len + tail_len) };
                return Err(ShellError::Io {
                    op: "munmap(reservation tail)",
                    source,
                });
            }
        }

        let base = NonNull::new(aligned_ptr).expect("mmap returned a non-null aligned address");
        Ok(Self { base, len })
    }

    /// Returns the 1 GiB-aligned base pointer of the reservation (`GPA 0`).
    pub const fn base(&self) -> NonNull<u8> {
        self.base
    }

    /// Returns the reserved GPA limit in bytes.
    pub const fn len(&self) -> u64 {
        self.len as u64
    }

    /// Translates `gpa` to `base + gpa`, returning `None` if `gpa >= self.len()`.
    pub fn hva(&self, gpa: Gpa) -> Option<NonNull<u8>> {
        let offset = usize::try_from(gpa.raw()).ok()?;
        if offset >= self.len {
            return None;
        }
        // SAFETY: `offset < self.len`, so `base + offset` stays strictly within this reservation.
        let ptr = unsafe { self.base.as_ptr().add(offset) };
        // SAFETY: `self.base` is non-null and `offset < self.len` cannot wrap through null.
        Some(unsafe { NonNull::new_unchecked(ptr) })
    }

    /// Translates `range.start()` to `base + range.start()`, returning `None` if `range` extends
    /// past `self.len()`.
    pub fn hva_range(&self, range: GpaRange) -> Option<NonNull<u8>> {
        let end = range.start().raw().checked_add(range.len())?;
        if end > self.len() {
            return None;
        }
        self.hva(range.start())
    }

    /// Maps `[file_offset, file_offset + gpa_range.len())` of `fd` into `gpa_range` using
    /// `MAP_SHARED | MAP_FIXED`.
    ///
    /// # Safety
    ///
    /// - The caller must guarantee no Rust references or concurrent unquiesced viewers rely on the
    ///   previous contents or mapping at `gpa_range`.
    /// - `fd` must cover at least `file_offset + gpa_range.len()` bytes (or be sealed at that size)
    ///   so subsequent accesses cannot trigger `SIGBUS`.
    pub unsafe fn map_fd_fixed(
        &self,
        gpa_range: GpaRange,
        fd: BorrowedFd<'_>,
        file_offset: u64,
        prot: ProtFlags,
    ) -> Result<NonNull<u8>, ShellError> {
        let (target, len) = self.validate_subrange(gpa_range)?;
        let page = backing::host_page_size();
        if !page.is_aligned(file_offset) {
            return Err(ShellError::Unaligned {
                what: "file_offset",
                value: file_offset,
                align: page.get(),
            });
        }

        // SAFETY: `target..target + len` lies strictly inside this owned reservation, is
        // page-aligned, and the caller upholds the `fd` length and concurrency preconditions.
        let mapped = unsafe {
            mm::mmap(
                target.as_ptr().cast(),
                len,
                prot,
                MapFlags::SHARED | MapFlags::FIXED,
                fd,
                file_offset,
            )
        }
        .map_err(|source| ShellError::Io {
            op: "mmap(MAP_FIXED)",
            source,
        })?;

        debug_assert_eq!(mapped.cast::<u8>(), target.as_ptr());
        Ok(NonNull::new(mapped.cast::<u8>()).expect("MAP_FIXED mmap returned non-null"))
    }

    /// Restores `gpa_range` to an anonymous `PROT_NONE` guard mapping via `MAP_FIXED`, keeping the
    /// outer reservation contiguous and free of VA holes.
    ///
    /// # Safety
    ///
    /// The caller must have completed the full retire barrier (all external projections revoked,
    /// QSBR grace period passed, and all in-flight leases drained) so no thread or DMA engine can
    /// dereference pointers into `gpa_range` once it becomes `PROT_NONE`.
    pub unsafe fn restore_none(&self, gpa_range: GpaRange) -> Result<(), ShellError> {
        let (target, len) = self.validate_subrange(gpa_range)?;

        // SAFETY: `target..target + len` lies strictly inside this owned reservation, is
        // page-aligned, and the caller guarantees no active readers remain.
        let mapped = unsafe {
            mm::mmap_anonymous(
                target.as_ptr().cast(),
                len,
                ProtFlags::empty(),
                MapFlags::PRIVATE | MapFlags::NORESERVE | MapFlags::FIXED,
            )
        }
        .map_err(|source| ShellError::Io {
            op: "mmap_anonymous(restore_none)",
            source,
        })?;

        debug_assert_eq!(mapped.cast::<u8>(), target.as_ptr());
        Ok(())
    }

    fn validate_subrange(&self, gpa_range: GpaRange) -> Result<(NonNull<u8>, usize), ShellError> {
        let page = backing::host_page_size();
        let start = gpa_range.start().raw();
        let len_u64 = gpa_range.len();
        if !page.is_aligned(start) {
            return Err(ShellError::Unaligned {
                what: "gpa_range start",
                value: start,
                align: page.get(),
            });
        }
        if !page.is_aligned(len_u64) {
            return Err(ShellError::Unaligned {
                what: "gpa_range len",
                value: len_u64,
                align: page.get(),
            });
        }
        let target = self
            .hva_range(gpa_range)
            .ok_or(ShellError::OutOfReservation {
                range: gpa_range,
                limit: self.len(),
            })?;
        let len = usize::try_from(len_u64).map_err(|_| ShellError::SizeOverflow {
            what: "gpa_range len",
            value: len_u64,
        })?;
        Ok((target, len))
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        // SAFETY: `[self.base, self.base + self.len)` was mapped by `Self::new`, kept hole-free
        // throughout its lifetime, and is unmapped exactly once on VM teardown.
        let res = unsafe { mm::munmap(self.base.as_ptr().cast(), self.len) };
        debug_assert!(res.is_ok(), "munmap(reservation) failed: {res:?}");
    }
}

#[cfg(test)]
mod tests {
    use primitive::{Gpa, GpaRange};

    use super::{RESERVATION_ALIGN, Reservation};
    use crate::backing;
    use crate::backing::ShellError;

    #[test]
    fn base_is_1gib_aligned_and_hva_equals_base_plus_gpa() {
        let page = backing::host_page_size().get();
        let limit = 4 * page;
        let res = Reservation::new(limit).unwrap();

        assert_eq!(res.len(), limit);
        assert_eq!((res.base().as_ptr() as usize) & (RESERVATION_ALIGN - 1), 0);

        let hva0 = res.hva(0.into()).unwrap();
        let hva_mid = res.hva(Gpa::new(page + 0x123)).unwrap();
        assert_eq!(hva0, res.base());
        assert_eq!(
            (hva_mid.as_ptr() as usize) - (hva0.as_ptr() as usize),
            (page + 0x123) as usize
        );
        assert!(res.hva(Gpa::new(limit)).is_none());

        let exact = GpaRange::from_start_len(0.into(), limit).unwrap();
        assert_eq!(res.hva_range(exact), Some(res.base()));
        let over = GpaRange::from_start_len(Gpa::new(limit - page), 2 * page).unwrap();
        assert!(res.hva_range(over).is_none());

        assert!(matches!(Reservation::new(0), Err(ShellError::ZeroSized)));
        assert!(matches!(
            Reservation::new(page + 1),
            Err(ShellError::Unaligned { .. })
        ));
    }
}
