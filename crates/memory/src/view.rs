//! Immutable in-process memory views, atomic publication (`ViewCell`), and QSBR-guarded access.

use std::collections::{BTreeMap, BTreeSet};
use std::marker::PhantomData;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicPtr, Ordering};

use primitive::{Gpa, GpaRange};

use crate::dirty::DirtyBitmap;
use crate::host::HostMemory;
use crate::id::RegionId;
use crate::lease::{
    DirtySpan, GuestReadLease, GuestWriteLease, LeaseCounterRef, LeaseTable, LeaseToken, RawSegment,
};
use crate::map::{MemoryAccess, MemoryMap, RegionKind};
use crate::pow2::Pow2;
use crate::qsbr::{GracePeriodPassed, OnlineReader, QsbrDomain};

/// Device-owned `virtio-mem` plugged-block input merged with [`MemoryMap`] when building a
/// [`ViewSnapshot`].
#[derive(Debug, Clone, Copy)]
pub struct VirtioMemViewInput<'a> {
    pub region: RegionId,
    pub block_size: Pow2,
    pub plugged: &'a [bool],
}

/// Errors returned by [`ViewSnapshot::build`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ViewError {
    #[error("missing virtio-mem plugged-block input for mapped region {0:?}")]
    MissingVirtioMemInput(RegionId),
    #[error("virtio-mem input references {0:?}, which is not a VirtioMem region in MemoryMap")]
    UnexpectedVirtioMemInput(RegionId),
    #[error("duplicate virtio-mem input for region {0:?}")]
    DuplicateVirtioMemInput(RegionId),
    #[error(
        "virtio-mem region {region:?} length {region_len} is not aligned to block size {block_size}"
    )]
    VirtioMemBlockSizeMismatch {
        region: RegionId,
        block_size: u64,
        region_len: u64,
    },
    #[error(
        "virtio-mem region {region:?} plugged bitmap length {actual} does not match expected {expected}"
    )]
    VirtioMemPluggedLenMismatch {
        region: RegionId,
        expected: u64,
        actual: usize,
    },
    #[error("region {region:?} length {len} overflows usize")]
    RegionSizeOverflow { region: RegionId, len: u64 },
}

/// Errors returned by [`ViewGuard`] short accesses and lease acquisitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AccessError {
    #[error("GPA {0:?} is not mapped in the current view")]
    Unmapped(Gpa),
    #[error("GPA {gpa:?} lies in an unplugged virtio-mem block of region {region:?}")]
    Unplugged { region: RegionId, gpa: Gpa },
    #[error("GPA {0:?} lies in a read-only region")]
    ReadOnly(Gpa),
    #[error("guest address range overflow")]
    Overflow,
}

#[derive(Debug)]
enum ViewKind {
    Static,
    Counted(LeaseCounterRef),
    VirtioMem {
        block_size: Pow2,
        plugged: Box<[bool]>,
        counters: Box<[LeaseCounterRef]>,
    },
}

#[derive(Debug)]
struct ViewRegion {
    id: RegionId,
    range: GpaRange,
    hva: NonNull<u8>,
    access: MemoryAccess,
    dirty: Option<Arc<DirtyBitmap>>,
    kind: ViewKind,
}

/// Immutable, sorted in-process guest memory snapshot published atomically via [`ViewCell`].
#[derive(Debug)]
pub struct ViewSnapshot {
    version: u64,
    regions: Vec<ViewRegion>,
}

// SAFETY: `ViewSnapshot` is immutable after construction and every `hva` pointer derives from a
// `HostMemory` reservation that outlives the `ViewCell` (VA lifetime drop-order contract).
unsafe impl Send for ViewSnapshot {}

// SAFETY: Shared references to `ViewSnapshot` are read-only; underlying `DirtyBitmap` and
// `LeaseCounter` use atomic operations.
unsafe impl Sync for ViewSnapshot {}

impl ViewSnapshot {
    /// Builds an immutable [`ViewSnapshot`] from `map`, `host`, device-owned `virtio_mem` inputs,
    /// `hidden` (currently retiring) regions, persistent [`LeaseTable`], and per-region dirty
    /// bitmaps.
    ///
    /// Only regions currently mapped in `host` and absent from `hidden` are included.
    pub fn build(
        version: u64,
        map: &MemoryMap,
        host: &HostMemory,
        virtio_mem: &[VirtioMemViewInput<'_>],
        hidden: &BTreeSet<RegionId>,
        leases: &mut LeaseTable,
        dirty: &BTreeMap<RegionId, Arc<DirtyBitmap>>,
    ) -> Result<Self, ViewError> {
        let mut vmem_inputs = BTreeMap::new();
        for input in virtio_mem {
            if vmem_inputs.insert(input.region, input).is_some() {
                return Err(ViewError::DuplicateVirtioMemInput(input.region));
            }
            let Some((_, record)) = map.region(input.region) else {
                return Err(ViewError::UnexpectedVirtioMemInput(input.region));
            };
            if !matches!(record.kind, RegionKind::VirtioMem { .. }) {
                return Err(ViewError::UnexpectedVirtioMemInput(input.region));
            }
        }

        let mut regions = Vec::new();
        for (range, record) in map.regions() {
            if hidden.contains(&record.id) {
                continue;
            }
            if host.mapped_range(record.id) != Some(range) {
                continue;
            }
            let Some(hva) = host.hva(range.start()) else {
                continue;
            };
            if usize::try_from(range.len()).is_err() {
                return Err(ViewError::RegionSizeOverflow {
                    region: record.id,
                    len: range.len(),
                });
            }

            let kind = match record.kind {
                RegionKind::Ram | RegionKind::Firmware => ViewKind::Static,
                RegionKind::Dimm | RegionKind::Pmem => {
                    ViewKind::Counted(leases.counter(record.id, None))
                }
                RegionKind::VirtioMem { .. } => {
                    let input = vmem_inputs
                        .get(&record.id)
                        .ok_or(ViewError::MissingVirtioMemInput(record.id))?;
                    if !input.block_size.is_aligned(range.len()) {
                        return Err(ViewError::VirtioMemBlockSizeMismatch {
                            region: record.id,
                            block_size: input.block_size.get(),
                            region_len: range.len(),
                        });
                    }
                    let expected = range.len() / input.block_size.get();
                    if input.plugged.len() as u64 != expected {
                        return Err(ViewError::VirtioMemPluggedLenMismatch {
                            region: record.id,
                            expected,
                            actual: input.plugged.len(),
                        });
                    }
                    let counters = (0..expected)
                        .map(|block| leases.counter(record.id, Some(block)))
                        .collect();
                    ViewKind::VirtioMem {
                        block_size: input.block_size,
                        plugged: input.plugged.into(),
                        counters,
                    }
                }
            };

            regions.push(ViewRegion {
                id: record.id,
                range,
                hva,
                access: record.access,
                dirty: dirty.get(&record.id).cloned(),
                kind,
            });
        }

        Ok(Self { version, regions })
    }

    /// Returns the monotonic snapshot version assigned by the writer.
    pub const fn version(&self) -> u64 {
        self.version
    }

    /// Returns the number of visible regions in this snapshot.
    pub fn region_count(&self) -> usize {
        self.regions.len()
    }

    fn find_region(&self, gpa: Gpa) -> Option<&ViewRegion> {
        let idx = self.regions.partition_point(|r| r.range.start() <= gpa);
        if idx == 0 {
            return None;
        }
        let region = &self.regions[idx - 1];
        region.range.contains(gpa).then_some(region)
    }
}

/// Atomic pointer cell publishing the active [`ViewSnapshot`] to QSBR readers.
#[derive(Debug)]
pub struct ViewCell {
    ptr: AtomicPtr<ViewSnapshot>,
}

// SAFETY: `ViewCell` synchronizes snapshot swaps via `AcqRel`/`Acquire` on an owned `Box` pointer,
// and old snapshots are reclaimed only after a QSBR grace period proves no reader dereferences them.
unsafe impl Send for ViewCell {}

// SAFETY: Readers only load the immutable snapshot pointer with `Acquire` while online in QSBR.
unsafe impl Sync for ViewCell {}

impl ViewCell {
    /// Creates a new [`ViewCell`] publishing `initial`.
    pub fn new(initial: Box<ViewSnapshot>) -> Self {
        Self {
            ptr: AtomicPtr::new(Box::into_raw(initial)),
        }
    }

    /// Atomically publishes `next` and returns the displaced [`RetiredSnapshot`] stamped with
    /// `domain`'s current epoch.
    ///
    /// The caller must later start a QSBR grace period via `domain.start_grace()`, poll until
    /// [`GracePeriodPassed`], and pass that proof to [`RetiredSnapshot::free`].
    pub fn publish(&self, domain: &QsbrDomain, next: Box<ViewSnapshot>) -> RetiredSnapshot {
        let next_ptr = Box::into_raw(next);
        let old_ptr = self.ptr.swap(next_ptr, Ordering::AcqRel);
        let epoch_at_publish = domain.current_epoch();
        RetiredSnapshot {
            ptr: Some(NonNull::new(old_ptr).expect("ViewCell never holds a null pointer")),
            epoch_at_publish,
        }
    }
}

impl Drop for ViewCell {
    fn drop(&mut self) {
        let ptr = *self.ptr.get_mut();
        // SAFETY: `&mut self` in `Drop` guarantees no `ViewGuard<'r>` borrows `self`, and `ptr`
        // originated from `Box::into_raw`.
        unsafe {
            drop(Box::from_raw(ptr));
        }
    }
}

/// Displaced [`ViewSnapshot`] awaiting a QSBR grace period before it can be freed safely.
#[derive(Debug)]
pub struct RetiredSnapshot {
    ptr: Option<NonNull<ViewSnapshot>>,
    epoch_at_publish: u64,
}

// SAFETY: `RetiredSnapshot` uniquely owns the displaced heap allocation and is freed only after a
// QSBR grace period strictly post-dating publication.
unsafe impl Send for RetiredSnapshot {}

impl RetiredSnapshot {
    /// Returns the global QSBR epoch recorded immediately after this snapshot was swapped out.
    pub const fn epoch_at_publish(&self) -> u64 {
        self.epoch_at_publish
    }

    /// Frees the retired snapshot if `proof` proves a grace period started strictly after
    /// publication (`proof.target() > self.epoch_at_publish()`).
    ///
    /// Returns `Err(self)` without freeing if `proof` is too old.
    pub fn free(mut self, proof: &GracePeriodPassed) -> Result<(), Self> {
        if proof.target() <= self.epoch_at_publish {
            return Err(self);
        }
        if let Some(ptr) = self.ptr.take() {
            // SAFETY: `proof.target() > self.epoch_at_publish` guarantees a full QSBR grace period
            // started after `ViewCell::publish` has completed, so no reader can access `ptr`.
            unsafe {
                drop(Box::from_raw(ptr.as_ptr()));
            }
        }
        Ok(())
    }
}

impl Drop for RetiredSnapshot {
    fn drop(&mut self) {
        if self.ptr.is_some() {
            // Leak conservatively rather than risking a use-after-free.
            debug_assert!(
                std::thread::panicking(),
                "RetiredSnapshot dropped without calling free(&GracePeriodPassed); leaking snapshot to avoid UAF"
            );
        }
    }
}

impl OnlineReader {
    /// Enters a short read critical section against `cell`.
    ///
    /// Borrowing `&'r mut self` prevents calling [`Self::quiescent`] or [`Self::offline`] while
    /// the returned [`ViewGuard`] is alive.
    pub fn view<'r>(&'r mut self, cell: &'r ViewCell) -> ViewGuard<'r> {
        let ptr = cell.ptr.load(Ordering::Acquire);
        // SAFETY: `self` is an online QSBR reader, so `ptr` stays valid and immutable until after
        // this guard drops and the caller subsequently reports `quiescent()` or goes `offline()`.
        let snapshot = unsafe { &*ptr };
        ViewGuard {
            snapshot,
            _reader: PhantomData,
        }
    }
}

/// `!Send + !Sync` short critical-section view guard borrowing `&'r mut OnlineReader`.
#[derive(Debug)]
pub struct ViewGuard<'r> {
    snapshot: &'r ViewSnapshot,
    _reader: PhantomData<(&'r mut OnlineReader, *const ())>,
}

struct ResolvedPiece<'r> {
    region: &'r ViewRegion,
    region_offset: u64,
    gpa: Gpa,
    ptr: NonNull<u8>,
    len: usize,
    counter: Option<&'r LeaseCounterRef>,
}

impl<'r> ViewGuard<'r> {
    /// Returns the version of the snapshot pinned by this critical section.
    pub const fn version(&self) -> u64 {
        self.snapshot.version()
    }

    /// Reads `dst.len()` bytes starting at `gpa` using volatile loads, spanning multiple adjacent
    /// mapped/plugged regions if necessary.
    ///
    /// Validates the full range before touching `dst`, so errors leave `dst` unmodified.
    pub fn read(&self, gpa: Gpa, dst: &mut [u8]) -> Result<(), AccessError> {
        let pieces = self.resolve_range(gpa, dst.len(), false)?;
        let mut dst_off = 0_usize;
        for piece in pieces {
            for i in 0..piece.len {
                // SAFETY: `piece.ptr + i` lies inside a mapped, plugged region in the live QSBR
                // snapshot; volatile read avoids forming Rust references to guest-shared memory.
                dst[dst_off + i] = unsafe { piece.ptr.as_ptr().add(i).read_volatile() };
            }
            dst_off += piece.len;
        }
        Ok(())
    }

    /// Writes `src` starting at `gpa` using volatile stores and immediately marks affected pages
    /// in any attached [`DirtyBitmap`].
    ///
    /// Validates the full range before performing any write, so errors perform zero writes.
    pub fn write(&self, gpa: Gpa, src: &[u8]) -> Result<(), AccessError> {
        let pieces = self.resolve_range(gpa, src.len(), true)?;
        let mut src_off = 0_usize;
        for piece in pieces {
            for i in 0..piece.len {
                // SAFETY: `piece.ptr + i` lies inside a mapped, writable, plugged region in the
                // live QSBR snapshot; volatile store avoids forming Rust references to guest RAM.
                unsafe { piece.ptr.as_ptr().add(i).write_volatile(src[src_off + i]) };
            }
            if let Some(bm) = &piece.region.dirty {
                bm.mark(piece.region_offset, piece.len);
            }
            src_off += piece.len;
        }
        Ok(())
    }

    /// Acquires an owned [`GuestReadLease`] covering every `(gpa, len)` scatter-gather entry,
    /// splitting across region and `virtio-mem` block boundaries and deduplicating lease counters.
    ///
    /// On error, zero lease counters are incremented.
    pub fn lease_read(&self, ranges: &[(Gpa, usize)]) -> Result<GuestReadLease, AccessError> {
        let mut segments = Vec::with_capacity(ranges.len());
        let mut counters: Vec<LeaseCounterRef> = Vec::new();

        for &(gpa, len) in ranges {
            let pieces = self.resolve_range(gpa, len, false)?;
            for piece in pieces {
                segments.push(RawSegment {
                    ptr: piece.ptr,
                    len: piece.len,
                    gpa: piece.gpa,
                });
                if let Some(counter) = piece.counter
                    && !counters
                        .iter()
                        .any(|existing| Arc::ptr_eq(existing, counter))
                {
                    counters.push(Arc::clone(counter));
                }
            }
        }

        let tokens = counters.into_iter().map(LeaseToken::acquire).collect();
        Ok(GuestReadLease::new(segments, tokens))
    }

    /// Acquires an owned [`GuestWriteLease`] covering every `(gpa, len)` scatter-gather entry,
    /// enforcing write permissions, splitting across region and `virtio-mem` block boundaries, and
    /// deduplicating lease counters.
    ///
    /// On error, zero lease counters are incremented.
    pub fn lease_write(&self, ranges: &[(Gpa, usize)]) -> Result<GuestWriteLease, AccessError> {
        let mut segments = Vec::with_capacity(ranges.len());
        let mut dirty = Vec::with_capacity(ranges.len());
        let mut counters: Vec<LeaseCounterRef> = Vec::new();

        for &(gpa, len) in ranges {
            let pieces = self.resolve_range(gpa, len, true)?;
            for piece in pieces {
                segments.push(RawSegment {
                    ptr: piece.ptr,
                    len: piece.len,
                    gpa: piece.gpa,
                });
                dirty.push(DirtySpan {
                    bitmap: piece.region.dirty.clone(),
                    region_offset: piece.region_offset,
                    len: piece.len,
                });
                if let Some(counter) = piece.counter
                    && !counters
                        .iter()
                        .any(|existing| Arc::ptr_eq(existing, counter))
                {
                    counters.push(Arc::clone(counter));
                }
            }
        }

        let tokens = counters.into_iter().map(LeaseToken::acquire).collect();
        Ok(GuestWriteLease::new(segments, dirty, tokens))
    }

    fn resolve_range(
        &self,
        gpa: Gpa,
        len: usize,
        need_write: bool,
    ) -> Result<Vec<ResolvedPiece<'r>>, AccessError> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let last_delta = (len as u64) - 1;
        if gpa.raw().checked_add(last_delta).is_none() {
            return Err(AccessError::Overflow);
        }

        let mut pieces = Vec::new();
        let mut cur_gpa = gpa;
        let mut remaining = len;

        while remaining > 0 {
            let region = self
                .snapshot
                .find_region(cur_gpa)
                .ok_or(AccessError::Unmapped(cur_gpa))?;
            if need_write && region.access == MemoryAccess::ReadOnly {
                return Err(AccessError::ReadOnly(cur_gpa));
            }

            let region_offset = cur_gpa.raw() - region.range.start().raw();
            let region_avail_u64 = region.range.len() - region_offset;
            let region_avail = usize::try_from(region_avail_u64).unwrap_or(usize::MAX);

            let (chunk, counter) = match &region.kind {
                ViewKind::Static => (remaining.min(region_avail), None),
                ViewKind::Counted(counter) => (remaining.min(region_avail), Some(counter)),
                ViewKind::VirtioMem {
                    block_size,
                    plugged,
                    counters,
                } => {
                    let block_idx = (region_offset / block_size.get()) as usize;
                    if !plugged[block_idx] {
                        return Err(AccessError::Unplugged {
                            region: region.id,
                            gpa: cur_gpa,
                        });
                    }
                    let block_offset = region_offset & (block_size.get() - 1);
                    let block_avail_u64 = block_size.get() - block_offset;
                    let block_avail = usize::try_from(block_avail_u64).unwrap_or(usize::MAX);
                    (
                        remaining.min(region_avail).min(block_avail),
                        Some(&counters[block_idx]),
                    )
                }
            };

            let offset_usize = usize::try_from(region_offset).map_err(|_| AccessError::Overflow)?;
            // SAFETY: `region_offset + chunk <= region.range.len()`, so `region.hva + offset`
            // stays strictly within the mapped region.
            let ptr = unsafe { NonNull::new_unchecked(region.hva.as_ptr().add(offset_usize)) };
            pieces.push(ResolvedPiece {
                region,
                region_offset,
                gpa: cur_gpa,
                ptr,
                len: chunk,
                counter,
            });

            remaining -= chunk;
            if remaining > 0 {
                cur_gpa = cur_gpa
                    .checked_add(chunk as u64)
                    .ok_or(AccessError::Overflow)?;
            }
        }

        Ok(pieces)
    }
}
