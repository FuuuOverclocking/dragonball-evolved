//! Host memory backing objects (`SealedMemfd`), runtime page-size query, and shell errors.

use std::ffi::CStr;

use primitive::GpaRange;
use rustix::fd::{AsFd, BorrowedFd, OwnedFd};
use rustix::fs::{
    FallocateFlags, MemfdFlags, SealFlags, fallocate, fcntl_add_seals, fstat, ftruncate,
    memfd_create,
};

use crate::id::{BackingId, RegionId};
use crate::pow2::Pow2;

/// Queries the host OS base page size at runtime (`sysconf(_SC_PAGESIZE)`).
///
/// Production code must never hardcode `4096` or `0x1000`.
pub fn host_page_size() -> Pow2 {
    let size = u64::try_from(rustix::param::page_size()).expect("host page size fits in u64");
    Pow2::new(size).expect("host OS page size must be a non-zero power of two")
}

/// Errors returned by memory shell operations (`backing`, `reservation`, `host`).
#[derive(Debug, thiserror::Error)]
pub enum ShellError {
    #[error("{op} failed: {source}")]
    Io {
        op: &'static str,
        #[source]
        source: rustix::io::Errno,
    },
    #[error("unsupported shell operation: {0}")]
    Unsupported(&'static str),
    #[error("size must be non-zero")]
    ZeroSized,
    #[error("{what} ({value:#x}) is not aligned to {align:#x}")]
    Unaligned {
        what: &'static str,
        value: u64,
        align: u64,
    },
    #[error("range [{offset:#x}, +{len:#x}) exceeds backing size {backing_size:#x}")]
    OutOfBacking {
        offset: u64,
        len: u64,
        backing_size: u64,
    },
    #[error("GPA range {range:?} exceeds reservation limit {limit:#x}")]
    OutOfReservation { range: GpaRange, limit: u64 },
    #[error("{what} ({value:#x}) overflows usize or address arithmetic")]
    SizeOverflow { what: &'static str, value: u64 },
    #[error("fstat reported negative st_blocks {0}")]
    NegativeBlocks(i64),
    #[error("runtime unmap of RAM region {0:?} is forbidden; punch holes instead")]
    RamUnmapForbidden(RegionId),
    #[error("host backing {0:?} already exists")]
    BackingAlreadyExists(BackingId),
    #[error("host backing {0:?} does not exist")]
    BackingMissing(BackingId),
    #[error("region {0:?} is already mapped")]
    AlreadyMapped(RegionId),
    #[error("region {0:?} is not mapped")]
    RegionNotMapped(RegionId),
    #[error("GPA range {range:?} overlaps already mapped region {existing:?}")]
    RegionOverlap { existing: RegionId, range: GpaRange },
}

/// Fixed-size, sealed `memfd` backing for guest memory.
///
/// Created with `MFD_CLOEXEC | MFD_ALLOW_SEALING`, sized via `ftruncate`, and sealed with
/// `F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL` (deliberately omitting `F_SEAL_WRITE` so guest
/// writes and hole punching remain permitted).
#[derive(Debug)]
pub struct SealedMemfd {
    fd: OwnedFd,
    size: u64,
}

impl SealedMemfd {
    /// Creates and seals a new `memfd` of `size` bytes.
    ///
    /// `size` must be non-zero and a multiple of [`host_page_size`].
    pub fn create(name: &CStr, size: u64) -> Result<Self, ShellError> {
        if size == 0 {
            return Err(ShellError::ZeroSized);
        }
        let page = host_page_size();
        if !page.is_aligned(size) {
            return Err(ShellError::Unaligned {
                what: "backing size",
                value: size,
                align: page.get(),
            });
        }

        let fd = memfd_create(name, MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING).map_err(
            |source| ShellError::Io {
                op: "memfd_create",
                source,
            },
        )?;
        ftruncate(&fd, size).map_err(|source| ShellError::Io {
            op: "ftruncate",
            source,
        })?;
        fcntl_add_seals(&fd, SealFlags::SHRINK | SealFlags::GROW | SealFlags::SEAL).map_err(
            |source| ShellError::Io {
                op: "fcntl_add_seals",
                source,
            },
        )?;

        Ok(Self { fd, size })
    }

    /// Borrows the underlying file descriptor.
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    /// Returns the fixed size of this backing in bytes.
    pub const fn size(&self) -> u64 {
        self.size
    }

    /// Releases pages in `[offset, offset + len)` back to the OS while preserving file size
    /// (`fallocate(FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE)`).
    ///
    /// Both `offset` and `len` must be aligned to [`host_page_size`], `len` must be non-zero, and
    /// `offset + len` must not exceed [`Self::size`].
    pub fn punch_hole(&self, offset: u64, len: u64) -> Result<(), ShellError> {
        if len == 0 {
            return Err(ShellError::ZeroSized);
        }
        let page = host_page_size();
        if !page.is_aligned(offset) {
            return Err(ShellError::Unaligned {
                what: "punch_hole offset",
                value: offset,
                align: page.get(),
            });
        }
        if !page.is_aligned(len) {
            return Err(ShellError::Unaligned {
                what: "punch_hole len",
                value: len,
                align: page.get(),
            });
        }
        if !offset.checked_add(len).is_some_and(|end| end <= self.size) {
            return Err(ShellError::OutOfBacking {
                offset,
                len,
                backing_size: self.size,
            });
        }

        fallocate(
            &self.fd,
            FallocateFlags::PUNCH_HOLE | FallocateFlags::KEEP_SIZE,
            offset,
            len,
        )
        .map_err(|source| ShellError::Io {
            op: "fallocate(PUNCH_HOLE)",
            source,
        })
    }

    /// Returns the bytes currently allocated in the page cache for this backing (`st_blocks * 512`).
    pub fn allocated_bytes(&self) -> Result<u64, ShellError> {
        let stat = fstat(&self.fd).map_err(|source| ShellError::Io {
            op: "fstat",
            source,
        })?;
        let blocks = u64::try_from(stat.st_blocks)
            .map_err(|_| ShellError::NegativeBlocks(stat.st_blocks))?;
        blocks.checked_mul(512).ok_or(ShellError::SizeOverflow {
            what: "allocated_bytes",
            value: blocks,
        })
    }
}

#[cfg(test)]
mod tests {
    use rustix::fs::ftruncate;

    use super::{SealedMemfd, ShellError, host_page_size};

    #[test]
    fn sealed_memfd_rejects_ftruncate_and_unaligned_args() {
        let page = host_page_size().get();
        assert!(matches!(
            SealedMemfd::create(c"test-zero", 0),
            Err(ShellError::ZeroSized)
        ));
        assert!(matches!(
            SealedMemfd::create(c"test-unaligned", page + 1),
            Err(ShellError::Unaligned { .. })
        ));

        let memfd = SealedMemfd::create(c"test-sealed", 2 * page).unwrap();
        assert_eq!(memfd.size(), 2 * page);
        assert_eq!(memfd.allocated_bytes().unwrap(), 0);

        // F_SEAL_SHRINK and F_SEAL_GROW prevent resizing in either direction.
        assert!(ftruncate(memfd.fd(), page).is_err());
        assert!(ftruncate(memfd.fd(), 4 * page).is_err());

        // Out-of-bounds and unaligned punch_hole calls are rejected cleanly.
        assert!(matches!(memfd.punch_hole(0, 0), Err(ShellError::ZeroSized)));
        assert!(matches!(
            memfd.punch_hole(1, page),
            Err(ShellError::Unaligned { .. })
        ));
        assert!(matches!(
            memfd.punch_hole(page, 2 * page),
            Err(ShellError::OutOfBacking { .. })
        ));
    }
}
