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

#[cfg(test)]
mod tests {
    use core::num::NonZeroU64;
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Arc;

    use primitive::{Gpa, GpaRange};

    use super::{AccessError, ViewCell, ViewError, ViewSnapshot, VirtioMemViewInput};
    use crate::backing::host_page_size;
    use crate::dirty::DirtyBitmap;
    use crate::host::HostMemory;
    use crate::id::{BackingId, RegionId};
    use crate::lease::{LeaseTable, observe_leases_drained};
    use crate::map::{BackingKind, BackingSpec, MemoryAccess, MemoryMap, RegionKind, RegionRecord};
    use crate::pow2::Pow2;
    use crate::qsbr::QsbrDomain;

    #[test]
    fn cross_region_rw_permissions_dirty_unplugged_and_cross_block_leases() {
        let page = host_page_size();
        let p = page.get();
        let block_size = Pow2::new(2 * p).unwrap();

        let b0 = BackingId::new(0);
        let ram_id = RegionId::new(1);
        let ro_id = RegionId::new(2);
        let vmem_id = RegionId::new(3);

        let ram_range = GpaRange::from_start_len(Gpa::new(0), 2 * p).unwrap();
        let ro_range = GpaRange::from_start_len(Gpa::new(2 * p), 2 * p).unwrap();
        // VirtioMem: 3 blocks of 2*p each (6*p total), placed at [6*p, 12*p).
        let vmem_range = GpaRange::from_start_len(Gpa::new(6 * p), 6 * p).unwrap();

        let map = MemoryMap::new()
            .add_backing(
                b0,
                BackingSpec {
                    size: 10 * p,
                    page_size: page,
                    kind: BackingKind::SealedMemfd,
                },
            )
            .unwrap()
            .add_region(
                ram_range,
                RegionRecord {
                    id: ram_id,
                    kind: RegionKind::Ram,
                    backing: b0,
                    backing_offset: 0,
                    access: MemoryAccess::ReadWrite,
                },
            )
            .unwrap()
            .add_region(
                ro_range,
                RegionRecord {
                    id: ro_id,
                    kind: RegionKind::Firmware,
                    backing: b0,
                    backing_offset: 2 * p,
                    access: MemoryAccess::ReadOnly,
                },
            )
            .unwrap()
            .add_region(
                vmem_range,
                RegionRecord {
                    id: vmem_id,
                    kind: RegionKind::VirtioMem {
                        slot_size: NonZeroU64::new(6 * p).unwrap(),
                    },
                    backing: b0,
                    backing_offset: 4 * p,
                    access: MemoryAccess::ReadWrite,
                },
            )
            .unwrap();

        let mut host = HostMemory::new(16 * p).unwrap();
        host.realize(&map).unwrap();

        // Missing VirtioMem input is rejected.
        let mut leases = LeaseTable::new();
        let dirty = BTreeMap::new();
        let hidden = BTreeSet::new();
        assert_eq!(
            ViewSnapshot::build(1, &map, &host, &[], &hidden, &mut leases, &dirty).unwrap_err(),
            ViewError::MissingVirtioMemInput(vmem_id)
        );

        let ram_bm = Arc::new(DirtyBitmap::new(2 * p, page));
        ram_bm.enable();
        let vmem_bm = Arc::new(DirtyBitmap::new(6 * p, page));
        vmem_bm.enable();
        let mut dirty = BTreeMap::new();
        dirty.insert(ram_id, Arc::clone(&ram_bm));
        dirty.insert(vmem_id, Arc::clone(&vmem_bm));

        // Blocks 0 and 1 plugged, block 2 unplugged.
        let plugged = [true, true, false];
        let vmem_input = [VirtioMemViewInput {
            region: vmem_id,
            block_size,
            plugged: &plugged,
        }];
        let snap =
            ViewSnapshot::build(1, &map, &host, &vmem_input, &hidden, &mut leases, &dirty).unwrap();
        assert_eq!(snap.version(), 1);
        assert_eq!(snap.region_count(), 3);

        let domain = Arc::new(QsbrDomain::new(2));
        let cell = ViewCell::new(Box::new(snap));
        let mut reader = domain.register().unwrap().online();

        {
            let guard = reader.view(&cell);
            assert_eq!(guard.version(), 1);

            // Write near the end of RAM, then read across the RAM -> ReadOnly Firmware boundary.
            let payload = [0x11_u8, 0x22, 0x33, 0x44];
            guard.write(Gpa::new(2 * p - 4), &payload).unwrap();
            assert_eq!(ram_bm.take(), vec![0b10]);

            // Cross-region read from RAM into ReadOnly Firmware succeeds.
            let mut buf = [0xaa_u8; 8];
            guard.read(Gpa::new(2 * p - 4), &mut buf).unwrap();
            assert_eq!(&buf[0..4], &payload);
            assert_eq!(&buf[4..8], &[0, 0, 0, 0]);

            // Cross-region write into ReadOnly Firmware fails without modifying RAM.
            assert_eq!(
                guard.write(Gpa::new(2 * p - 2), &[0xff; 4]),
                Err(AccessError::ReadOnly(Gpa::new(2 * p)))
            );
            let mut verify = [0_u8; 4];
            guard.read(Gpa::new(2 * p - 4), &mut verify).unwrap();
            assert_eq!(verify, payload);
            assert_eq!(ram_bm.take(), vec![0]);

            // Unmapped hole between Firmware [2p, 4p) and VirtioMem [6p, 12p).
            assert_eq!(
                guard.read(Gpa::new(4 * p), &mut verify),
                Err(AccessError::Unmapped(Gpa::new(4 * p)))
            );

            // Unplugged VirtioMem block 2 at [10p, 12p).
            assert_eq!(
                guard.read(Gpa::new(10 * p), &mut verify),
                Err(AccessError::Unplugged {
                    region: vmem_id,
                    gpa: Gpa::new(10 * p),
                })
            );

            // Static RAM lease holds zero counted tokens.
            let static_lease = guard.lease_read(&[(Gpa::new(0), 64)]).unwrap();
            assert_eq!(static_lease.token_count(), 0);
            drop(static_lease);

            // Cross-block VirtioMem write lease spanning block 0 and block 1 (plus a duplicate
            // segment in block 0) increments both block counters once each.
            let c0 = leases.get(vmem_id, Some(0)).unwrap();
            let c1 = leases.get(vmem_id, Some(1)).unwrap();
            let c2 = leases.get(vmem_id, Some(2)).unwrap();
            assert_eq!(c0.count(), 0);
            assert_eq!(c1.count(), 0);

            let lease = guard
                .lease_write(&[(Gpa::new(8 * p - 16), 32), (Gpa::new(6 * p), 16)])
                .unwrap();
            assert_eq!(lease.segments().len(), 3);
            assert_eq!(lease.token_count(), 2);
            assert_eq!(c0.count(), 1);
            assert_eq!(c1.count(), 1);
            assert_eq!(c2.count(), 0);

            // Write 24 bytes through segments (16 in block 0 last page, 8 in block 1 first page).
            let segs = lease.segments();
            assert_eq!(segs[0].len, 16);
            assert_eq!(segs[1].len, 16);
            // SAFETY: Segments point into valid writable plugged VirtioMem pages under this lease.
            unsafe {
                segs[0].ptr.as_ptr().write_volatile(0x7a);
                segs[1].ptr.as_ptr().write_volatile(0x7b);
            }
            lease.finish(24);
            assert_eq!(c0.count(), 0);
            assert_eq!(c1.count(), 0);
            // Block 0 page 1 (bit 1) and block 1 page 2 (bit 2) are dirty; block 0 page 0 (bit 0)
            // was not reached by `bytes_written = 24`.
            assert_eq!(vmem_bm.take(), vec![0b0110]);
        }

        // RetiredSnapshot::free rejects stale grace proof and accepts a fresh post-publish proof.
        let stale_ticket = domain.start_grace();
        reader.quiescent();
        let stale_proof = domain.poll(&stale_ticket).unwrap();

        let next_snap =
            ViewSnapshot::build(2, &map, &host, &vmem_input, &hidden, &mut leases, &dirty).unwrap();
        let retired = cell.publish(&domain, Box::new(next_snap));

        // Stale proof was started before publish -> rejected.
        let retired = retired
            .free(&stale_proof)
            .expect_err("stale grace proof must not free newly retired snapshot");

        // Fresh grace period started after publish -> accepted.
        let fresh_ticket = domain.start_grace();
        assert!(domain.poll(&fresh_ticket).is_err());
        reader.quiescent();
        let fresh_proof = domain.poll(&fresh_ticket).unwrap();

        // Check observe_leases_drained with a live lease vs dropped lease.
        let c0 = leases.get(vmem_id, Some(0)).unwrap();
        let live_lease = {
            let guard = reader.view(&cell);
            guard.lease_read(&[(Gpa::new(6 * p), 16)]).unwrap()
        };
        assert!(observe_leases_drained(&fresh_proof, std::slice::from_ref(&c0)).is_none());
        drop(live_lease);
        assert!(observe_leases_drained(&fresh_proof, std::slice::from_ref(&c0)).is_some());

        retired.free(&fresh_proof).unwrap();
    }

    #[test]
    fn counted_region_leases_and_hidden_exclusion() {
        let page = host_page_size();
        let p = page.get();

        let b0 = BackingId::new(0);
        let pmem_id = RegionId::new(10);
        let pmem_range = GpaRange::from_start_len(Gpa::new(0), 2 * p).unwrap();

        let map = MemoryMap::new()
            .add_backing(
                b0,
                BackingSpec {
                    size: 2 * p,
                    page_size: page,
                    kind: BackingKind::SealedMemfd,
                },
            )
            .unwrap()
            .add_region(
                pmem_range,
                RegionRecord {
                    id: pmem_id,
                    kind: RegionKind::Pmem,
                    backing: b0,
                    backing_offset: 0,
                    access: MemoryAccess::ReadWrite,
                },
            )
            .unwrap();

        let mut host = HostMemory::new(8 * p).unwrap();
        host.realize(&map).unwrap();

        let mut leases = LeaseTable::new();
        let dirty = BTreeMap::new();
        let hidden = BTreeSet::new();

        let snap1 = ViewSnapshot::build(1, &map, &host, &[], &hidden, &mut leases, &dirty).unwrap();
        let pmem_counter = leases.get(pmem_id, None).unwrap();
        let domain = Arc::new(QsbrDomain::new(1));
        let cell = ViewCell::new(Box::new(snap1));
        let mut reader = domain.register().unwrap().online();

        let lease = {
            let guard = reader.view(&cell);
            guard
                .lease_read(&[(Gpa::new(0), 8), (Gpa::new(p), 8)])
                .unwrap()
        };
        // Two segments in the same Pmem region deduplicate to a single lease token.
        assert_eq!(lease.segments().len(), 2);
        assert_eq!(lease.token_count(), 1);
        assert_eq!(pmem_counter.count(), 1);
        drop(lease);
        assert_eq!(pmem_counter.count(), 0);

        // Hiding `pmem_id` excludes it from the newly published snapshot.
        let mut hidden = BTreeSet::new();
        hidden.insert(pmem_id);
        let snap2 = ViewSnapshot::build(2, &map, &host, &[], &hidden, &mut leases, &dirty).unwrap();
        assert_eq!(snap2.region_count(), 0);
        let retired = cell.publish(&domain, Box::new(snap2));
        let ticket = domain.start_grace();
        reader.quiescent();
        let proof = domain.poll(&ticket).unwrap();
        retired.free(&proof).unwrap();

        let mut buf = [0_u8; 4];
        let guard = reader.view(&cell);
        assert_eq!(
            guard.read(Gpa::new(0), &mut buf),
            Err(AccessError::Unmapped(Gpa::new(0)))
        );
    }
}
