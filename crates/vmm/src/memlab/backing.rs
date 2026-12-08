//! Sealed `memfd` backing and VM-lifetime virtual address reservation for `memlab` scenarios.

use std::ptr::{NonNull, null_mut};

use rustix::fd::{AsFd, BorrowedFd, OwnedFd};
use rustix::fs::{
    FallocateFlags, MemfdFlags, SealFlags, fallocate, fcntl_add_seals, fstat, ftruncate,
    memfd_create,
};
use rustix::io::pread;
use rustix::mm::{MapFlags, ProtFlags, mmap, mmap_anonymous, munmap};

/// Test-only shortcut for x86-64 base page size.
///
/// Production code must never hardcode `PAGE_SIZE = 0x1000`: obtain the host page size at runtime
/// (e.g. `sysconf(_SC_PAGESIZE)`) and treat backing page size (e.g. hugetlbfs) as a backing
/// property.
pub(super) const PAGE_SIZE: usize = 0x1000;

/// Fixed-size, sealed `memfd` backing for guest memory.
pub(super) struct SealedMemfd {
    fd: OwnedFd,
    size: u64,
}

impl SealedMemfd {
    pub(super) fn new(name: &str, size: u64) -> Self {
        assert!(size > 0 && size.is_multiple_of(PAGE_SIZE as u64));
        let fd = memfd_create(name, MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING).unwrap();
        ftruncate(&fd, size).unwrap();
        fcntl_add_seals(&fd, SealFlags::SHRINK | SealFlags::GROW | SealFlags::SEAL).unwrap();
        Self { fd, size }
    }

    pub(super) fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    pub(super) fn size(&self) -> u64 {
        self.size
    }

    /// Reads a little-endian `u32` directly from the backing fd (bypassing any `mmap` view).
    pub(super) fn pread_u32(&self, offset: u64) -> u32 {
        assert!(offset.checked_add(4).is_some_and(|end| end <= self.size));
        let mut buf = [0_u8; 4];
        let n = pread(&self.fd, &mut buf[..], offset).unwrap();
        assert_eq!(n, 4);
        u32::from_le_bytes(buf)
    }

    /// Returns the number of bytes currently allocated to this `memfd` in page cache (`st_blocks * 512`).
    pub(super) fn allocated_bytes(&self) -> u64 {
        let blocks = fstat(&self.fd).unwrap().st_blocks;
        u64::try_from(blocks)
            .expect("st_blocks is non-negative")
            .checked_mul(512)
            .expect("allocated_bytes does not overflow u64")
    }

    /// Releases `[offset, offset + len)` back to the OS while keeping file size unchanged.
    pub(super) fn punch_hole(&self, offset: u64, len: u64) {
        assert!(len > 0);
        assert!(offset.is_multiple_of(PAGE_SIZE as u64));
        assert!(len.is_multiple_of(PAGE_SIZE as u64));
        assert!(offset.checked_add(len).is_some_and(|end| end <= self.size));
        fallocate(
            &self.fd,
            FallocateFlags::PUNCH_HOLE | FallocateFlags::KEEP_SIZE,
            offset,
            len,
        )
        .unwrap();
    }
}

/// Contiguous `PROT_NONE` virtual address reservation held for the lifetime of the test VM.
///
/// Sub-ranges are populated via `MAP_SHARED | MAP_FIXED` and never unmapped until `Drop`
/// (mappings stay resident in the reservation for the lifetime of the VM).
pub(super) struct Reservation {
    base: NonNull<u8>,
    len: usize,
}

impl Reservation {
    pub(super) fn new(len: usize) -> Self {
        assert!(len > 0 && len.is_multiple_of(PAGE_SIZE));
        // SAFETY: Anonymous `PROT_NONE` reservation with null address hint and non-zero length.
        let raw = unsafe {
            mmap_anonymous(
                null_mut(),
                len,
                ProtFlags::empty(),
                MapFlags::PRIVATE | MapFlags::NORESERVE,
            )
        }
        .unwrap();
        Self {
            base: NonNull::new(raw.cast::<u8>()).unwrap(),
            len,
        }
    }

    /// Maps `[file_offset, file_offset + len)` of `memfd` into `[offset, offset + len)` of this
    /// reservation with `MAP_SHARED | MAP_FIXED`.
    pub(super) fn map_shared(
        &mut self,
        offset: usize,
        memfd: &SealedMemfd,
        file_offset: u64,
        len: usize,
    ) -> NonNull<u8> {
        assert!(len > 0);
        assert!(offset.is_multiple_of(PAGE_SIZE));
        assert!(len.is_multiple_of(PAGE_SIZE));
        assert!(file_offset.is_multiple_of(PAGE_SIZE as u64));
        assert!(offset.checked_add(len).is_some_and(|end| end <= self.len));
        assert!(
            file_offset
                .checked_add(len as u64)
                .is_some_and(|end| end <= memfd.size())
        );

        // SAFETY: `offset + len <= self.len`, so `target` stays within the reserved range.
        let target = unsafe { self.base.as_ptr().add(offset) };
        // SAFETY: `target..target + len` lies strictly inside this owned reservation, and
        // `memfd` is sealed at `memfd.size() >= file_offset + len`.
        let mapped = unsafe {
            mmap(
                target.cast(),
                len,
                ProtFlags::READ | ProtFlags::WRITE,
                MapFlags::SHARED | MapFlags::FIXED,
                memfd.fd(),
                file_offset,
            )
        }
        .unwrap();
        assert_eq!(mapped.cast::<u8>(), target);
        NonNull::new(mapped.cast::<u8>()).unwrap()
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        // SAFETY: `self.base` and `self.len` came from `mmap_anonymous` and are unmapped once.
        unsafe {
            munmap(self.base.as_ptr().cast(), self.len).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ptr::copy_nonoverlapping;

    use super::{PAGE_SIZE, Reservation, SealedMemfd};

    #[test]
    fn shared_mapping_aliases_memfd_and_matches_pread() {
        let memfd = SealedMemfd::new("memlab-backing-test", (2 * PAGE_SIZE) as u64);
        let mut res = Reservation::new(2 * PAGE_SIZE);

        let ptr_a = res.map_shared(0, &memfd, 0, PAGE_SIZE);
        let ptr_b = res.map_shared(PAGE_SIZE, &memfd, 0, PAGE_SIZE);

        let val: u32 = 0xdead_beef;
        let bytes = val.to_le_bytes();
        // SAFETY: `ptr_a` points to a valid `PAGE_SIZE`-byte `READ | WRITE` mapping and
        // `0x40 + 4 <= PAGE_SIZE`.
        unsafe {
            copy_nonoverlapping(bytes.as_ptr(), ptr_a.as_ptr().add(0x40), bytes.len());
        }

        let mut observed = [0_u8; 4];
        // SAFETY: `ptr_b` aliases the same `PAGE_SIZE`-byte shared mapping at `0x40..0x44`.
        unsafe {
            copy_nonoverlapping(ptr_b.as_ptr().add(0x40), observed.as_mut_ptr(), 4);
        }
        assert_eq!(u32::from_le_bytes(observed), val);
        assert_eq!(memfd.pread_u32(0x40), val);
    }
}
