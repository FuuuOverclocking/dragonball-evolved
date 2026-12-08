use core::num::NonZeroU64;
use core::ops::Range;

use primitive::{Gpa, GpaRange};

use crate::pow2::Pow2;

/// Default `virtio-mem` dynamic KVM memslot size (1 GiB).
///
/// Overridable via advanced VM configuration; the final tail slot of a region whose size is not
/// a multiple of `slot_size` may be smaller than `slot_size` (matching QEMU `virtio-mem.c`).
pub const DEFAULT_SLOT_SIZE: u64 = 1 << 30;

/// User/device configuration for a `virtio-mem` region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtioMemConfig {
    pub base: Gpa,
    pub region_size: u64,
    pub block_size: u64,
    pub slot_size: u64,
}

/// Host and architecture constraints supplied by the shell when validating a `virtio-mem` layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostGeometry {
    pub host_page_size: Pow2,
    pub backing_page_size: Pow2,
    pub arch_min_block_size: Pow2,
    pub slot_budget: u32,
}

/// Validated `virtio-mem` region geometry derived from [`validate_virtio_mem_config`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtioMemGeometry {
    pub range: GpaRange,
    pub block_size: Pow2,
    pub slot_size: NonZeroU64,
    pub slot_count: u32,
    pub block_count: u64,
}

/// Errors returned by [`validate_virtio_mem_config`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum VirtioMemConfigError {
    #[error("block size {0} must be a non-zero power of two")]
    BlockSizeNotPowerOfTwo(u64),
    #[error("block size {block_size} is smaller than minimum required {min_block_size}")]
    BlockSizeTooSmall {
        block_size: u64,
        min_block_size: u64,
    },
    #[error("slot size {slot_size} must be at least block size {block_size}")]
    SlotSizeTooSmall { slot_size: u64, block_size: u64 },
    #[error("slot size {slot_size} is not a multiple of block size {block_size}")]
    SlotSizeNotMultipleOfBlock { slot_size: u64, block_size: u64 },
    #[error("host page size {host_page_size} overflows 64-page dirty-bitmap word alignment")]
    BitmapWordAlignOverflow { host_page_size: u64 },
    #[error(
        "slot size {slot_size} is not a multiple of dirty-bitmap word alignment {word_align} (64 * host_page_size)"
    )]
    SlotSizeNotBitmapWordAligned { slot_size: u64, word_align: u64 },
    #[error("region size {region_size} must be at least block size {block_size}")]
    RegionSizeTooSmall { region_size: u64, block_size: u64 },
    #[error("region size {region_size} is not a multiple of block size {block_size}")]
    RegionSizeNotMultipleOfBlock { region_size: u64, block_size: u64 },
    #[error(
        "tail slot size {tail_size} is not a multiple of dirty-bitmap word alignment {word_align} (64 * host_page_size)"
    )]
    TailSlotNotBitmapWordAligned { tail_size: u64, word_align: u64 },
    #[error("base address {base:?} is not aligned to {required_align}")]
    BaseUnaligned { base: Gpa, required_align: u64 },
    #[error("region [{base:?}, + {region_size}) overflows GPA space")]
    RangeOverflow { base: Gpa, region_size: u64 },
    #[error("region requires {needed} slots, exceeding budget {budget}")]
    TooManySlots { needed: u64, budget: u32 },
}

/// Returns the number of dynamic slots covering `region` at granularity `slot_size`,
/// or `None` if the count exceeds `u32::MAX`.
pub fn slot_count(region: GpaRange, slot_size: NonZeroU64) -> Option<u32> {
    let count = region.len().div_ceil(slot_size.get());
    u32::try_from(count).ok()
}

/// Returns the GPA range of dynamic slot `idx` within `region` at granularity `slot_size`.
///
/// The final slot may be shorter than `slot_size` when `region.len()` is not an exact multiple.
pub fn slot_range(region: GpaRange, slot_size: NonZeroU64, idx: u32) -> Option<GpaRange> {
    let count = slot_count(region, slot_size)?;
    if idx >= count {
        return None;
    }
    let offset = u64::from(idx).checked_mul(slot_size.get())?;
    let remaining = region.len().checked_sub(offset)?;
    let len = remaining.min(slot_size.get());
    let start = region.start().checked_add(offset)?;
    GpaRange::from_start_len(start, len)
}

/// Validates a `virtio-mem` region configuration against host and architecture constraints.
pub fn validate_virtio_mem_config(
    cfg: &VirtioMemConfig,
    host: &HostGeometry,
) -> Result<VirtioMemGeometry, VirtioMemConfigError> {
    // 1. block_size is a power of two and >= max(arch_min, host_page, backing_page).
    let block_size = Pow2::new(cfg.block_size)
        .ok_or(VirtioMemConfigError::BlockSizeNotPowerOfTwo(cfg.block_size))?;
    let min_block_size = host
        .arch_min_block_size
        .max(host.host_page_size)
        .max(host.backing_page_size);
    if block_size < min_block_size {
        return Err(VirtioMemConfigError::BlockSizeTooSmall {
            block_size: block_size.get(),
            min_block_size: min_block_size.get(),
        });
    }

    // 2. slot_size >= block_size and slot_size % block_size == 0.
    if cfg.slot_size < block_size.get() {
        return Err(VirtioMemConfigError::SlotSizeTooSmall {
            slot_size: cfg.slot_size,
            block_size: block_size.get(),
        });
    }
    if !block_size.is_aligned(cfg.slot_size) {
        return Err(VirtioMemConfigError::SlotSizeNotMultipleOfBlock {
            slot_size: cfg.slot_size,
            block_size: block_size.get(),
        });
    }
    let slot_size = NonZeroU64::new(cfg.slot_size).expect("slot_size >= block_size >= 1");

    // 3. slot_size % (64 * host_page_size) == 0 for u64-word-aligned KVM dirty bitmaps.
    let word_align = host.host_page_size.get().checked_mul(64).ok_or(
        VirtioMemConfigError::BitmapWordAlignOverflow {
            host_page_size: host.host_page_size.get(),
        },
    )?;
    if !cfg.slot_size.is_multiple_of(word_align) {
        return Err(VirtioMemConfigError::SlotSizeNotBitmapWordAligned {
            slot_size: cfg.slot_size,
            word_align,
        });
    }

    // 4. region_size >= block_size and region_size % block_size == 0.
    if cfg.region_size < block_size.get() {
        return Err(VirtioMemConfigError::RegionSizeTooSmall {
            region_size: cfg.region_size,
            block_size: block_size.get(),
        });
    }
    if !block_size.is_aligned(cfg.region_size) {
        return Err(VirtioMemConfigError::RegionSizeNotMultipleOfBlock {
            region_size: cfg.region_size,
            block_size: block_size.get(),
        });
    }

    // 5. Tail slot length must also be a multiple of 64 * host_page_size.
    let needed_slots = cfg.region_size.div_ceil(slot_size.get());
    let tail_size = cfg.region_size - (needed_slots - 1) * slot_size.get();
    if !tail_size.is_multiple_of(word_align) {
        return Err(VirtioMemConfigError::TailSlotNotBitmapWordAligned {
            tail_size,
            word_align,
        });
    }

    // 6. base aligned to max(block_size, backing_page_size).
    let base_align = block_size.max(host.backing_page_size);
    if !base_align.is_aligned(cfg.base.raw()) {
        return Err(VirtioMemConfigError::BaseUnaligned {
            base: cfg.base,
            required_align: base_align.get(),
        });
    }

    // 7. [base, base + region_size) must not overflow GPA space.
    let range = GpaRange::from_start_len(cfg.base, cfg.region_size).ok_or(
        VirtioMemConfigError::RangeOverflow {
            base: cfg.base,
            region_size: cfg.region_size,
        },
    )?;

    // 8. Total slot count must fit within slot_budget.
    if needed_slots > u64::from(host.slot_budget) {
        return Err(VirtioMemConfigError::TooManySlots {
            needed: needed_slots,
            budget: host.slot_budget,
        });
    }
    let slot_count = u32::try_from(needed_slots).expect("needed_slots <= slot_budget <= u32::MAX");
    let block_count = cfg.region_size / block_size.get();

    Ok(VirtioMemGeometry {
        range,
        block_size,
        slot_size,
        slot_count,
        block_count,
    })
}

impl VirtioMemGeometry {
    /// Returns the GPA range of dynamic slot `idx` (the final slot may be shorter).
    pub fn slot_range(&self, idx: u32) -> Option<GpaRange> {
        slot_range(self.range, self.slot_size, idx)
    }

    /// Returns the GPA range of block `idx`.
    pub fn block_range(&self, idx: u64) -> Option<GpaRange> {
        if idx >= self.block_count {
            return None;
        }
        let offset = idx.checked_mul(self.block_size.get())?;
        let start = self.range.start().checked_add(offset)?;
        GpaRange::from_start_len(start, self.block_size.get())
    }

    /// Returns the dynamic slot index containing block `idx`.
    pub fn slot_of_block(&self, idx: u64) -> Option<u32> {
        if idx >= self.block_count {
            return None;
        }
        let byte_offset = idx.checked_mul(self.block_size.get())?;
        u32::try_from(byte_offset / self.slot_size).ok()
    }

    /// Returns the half-open block index range covered by slot `idx`, or an empty range if
    /// `idx >= self.slot_count`.
    pub fn blocks_in_slot(&self, idx: u32) -> Range<u64> {
        if idx >= self.slot_count {
            return 0..0;
        }
        let blocks_per_slot = self.slot_size.get() / self.block_size.get();
        let start = u64::from(idx) * blocks_per_slot;
        let end = start.saturating_add(blocks_per_slot).min(self.block_count);
        start..end
    }
}

#[cfg(test)]
mod tests {
    use primitive::{Gpa, GpaRange};
    use proptest::{prop_assert, prop_assert_eq, proptest};

    use super::{
        DEFAULT_SLOT_SIZE, HostGeometry, VirtioMemConfig, VirtioMemConfigError,
        validate_virtio_mem_config,
    };
    use crate::pow2::Pow2;

    const KIB: u64 = 1 << 10;
    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;

    fn default_host() -> HostGeometry {
        HostGeometry {
            host_page_size: Pow2::new(4 * KIB).unwrap(),
            backing_page_size: Pow2::new(4 * KIB).unwrap(),
            arch_min_block_size: Pow2::new(2 * MIB).unwrap(),
            slot_budget: 256,
        }
    }

    #[test]
    fn default_1gib_slot_on_1_5gib_region_has_smaller_tail_slot() {
        let cfg = VirtioMemConfig {
            base: Gpa::new(4 * GIB),
            region_size: GIB + 512 * MIB,
            block_size: 2 * MIB,
            slot_size: DEFAULT_SLOT_SIZE,
        };
        let geom = validate_virtio_mem_config(&cfg, &default_host()).unwrap();
        assert_eq!(geom.slot_count, 2);
        assert_eq!(geom.block_count, 768);
        assert_eq!(
            geom.slot_range(0),
            GpaRange::from_start_len(Gpa::new(4 * GIB), GIB)
        );
        assert_eq!(
            geom.slot_range(1),
            GpaRange::from_start_len(Gpa::new(5 * GIB), 512 * MIB)
        );
        assert_eq!(geom.slot_range(2), None);
        assert_eq!(geom.blocks_in_slot(0), 0..512);
        assert_eq!(geom.blocks_in_slot(1), 512..768);
        assert_eq!(geom.blocks_in_slot(2), 0..0);
        assert_eq!(geom.slot_of_block(0), Some(0));
        assert_eq!(geom.slot_of_block(511), Some(0));
        assert_eq!(geom.slot_of_block(512), Some(1));
        assert_eq!(geom.slot_of_block(767), Some(1));
        assert_eq!(geom.slot_of_block(768), None);
    }

    #[test]
    fn rejects_every_invalid_rule() {
        let host = default_host();

        // 1a. BlockSizeNotPowerOfTwo
        assert_eq!(
            validate_virtio_mem_config(
                &VirtioMemConfig {
                    base: Gpa::new(0),
                    region_size: 6 * MIB,
                    block_size: 3 * MIB,
                    slot_size: 6 * MIB,
                },
                &host,
            ),
            Err(VirtioMemConfigError::BlockSizeNotPowerOfTwo(3 * MIB))
        );

        // 1b. BlockSizeTooSmall
        assert_eq!(
            validate_virtio_mem_config(
                &VirtioMemConfig {
                    base: Gpa::new(0),
                    region_size: 4 * MIB,
                    block_size: MIB,
                    slot_size: 2 * MIB,
                },
                &host,
            ),
            Err(VirtioMemConfigError::BlockSizeTooSmall {
                block_size: MIB,
                min_block_size: 2 * MIB,
            })
        );

        // 2a. SlotSizeTooSmall
        assert_eq!(
            validate_virtio_mem_config(
                &VirtioMemConfig {
                    base: Gpa::new(0),
                    region_size: 4 * MIB,
                    block_size: 2 * MIB,
                    slot_size: MIB,
                },
                &host,
            ),
            Err(VirtioMemConfigError::SlotSizeTooSmall {
                slot_size: MIB,
                block_size: 2 * MIB,
            })
        );

        // 2b. SlotSizeNotMultipleOfBlock
        assert_eq!(
            validate_virtio_mem_config(
                &VirtioMemConfig {
                    base: Gpa::new(0),
                    region_size: 6 * MIB,
                    block_size: 2 * MIB,
                    slot_size: 3 * MIB,
                },
                &host,
            ),
            Err(VirtioMemConfigError::SlotSizeNotMultipleOfBlock {
                slot_size: 3 * MIB,
                block_size: 2 * MIB,
            })
        );

        // 3. SlotSizeNotBitmapWordAligned (64 KiB host page => 4 MiB word align)
        let host_64k = HostGeometry {
            host_page_size: Pow2::new(64 * KIB).unwrap(),
            backing_page_size: Pow2::new(64 * KIB).unwrap(),
            arch_min_block_size: Pow2::new(2 * MIB).unwrap(),
            slot_budget: 256,
        };
        assert_eq!(
            validate_virtio_mem_config(
                &VirtioMemConfig {
                    base: Gpa::new(0),
                    region_size: 6 * MIB,
                    block_size: 2 * MIB,
                    slot_size: 2 * MIB,
                },
                &host_64k,
            ),
            Err(VirtioMemConfigError::SlotSizeNotBitmapWordAligned {
                slot_size: 2 * MIB,
                word_align: 4 * MIB,
            })
        );

        // 4a. RegionSizeTooSmall
        assert_eq!(
            validate_virtio_mem_config(
                &VirtioMemConfig {
                    base: Gpa::new(0),
                    region_size: MIB,
                    block_size: 2 * MIB,
                    slot_size: 4 * MIB,
                },
                &host,
            ),
            Err(VirtioMemConfigError::RegionSizeTooSmall {
                region_size: MIB,
                block_size: 2 * MIB,
            })
        );

        // 4b. RegionSizeNotMultipleOfBlock
        assert_eq!(
            validate_virtio_mem_config(
                &VirtioMemConfig {
                    base: Gpa::new(0),
                    region_size: 5 * MIB,
                    block_size: 2 * MIB,
                    slot_size: 4 * MIB,
                },
                &host,
            ),
            Err(VirtioMemConfigError::RegionSizeNotMultipleOfBlock {
                region_size: 5 * MIB,
                block_size: 2 * MIB,
            })
        );

        // 5. TailSlotNotBitmapWordAligned (64 KiB host page => 4 MiB align; 6 MiB region, 4 MiB slot => 2 MiB tail)
        assert_eq!(
            validate_virtio_mem_config(
                &VirtioMemConfig {
                    base: Gpa::new(0),
                    region_size: 6 * MIB,
                    block_size: 2 * MIB,
                    slot_size: 4 * MIB,
                },
                &host_64k,
            ),
            Err(VirtioMemConfigError::TailSlotNotBitmapWordAligned {
                tail_size: 2 * MIB,
                word_align: 4 * MIB,
            })
        );

        // 6. BaseUnaligned
        assert_eq!(
            validate_virtio_mem_config(
                &VirtioMemConfig {
                    base: Gpa::new(MIB),
                    region_size: 4 * MIB,
                    block_size: 2 * MIB,
                    slot_size: 4 * MIB,
                },
                &host,
            ),
            Err(VirtioMemConfigError::BaseUnaligned {
                base: Gpa::new(MIB),
                required_align: 2 * MIB,
            })
        );

        // 7. RangeOverflow
        assert_eq!(
            validate_virtio_mem_config(
                &VirtioMemConfig {
                    base: Gpa::new(u64::MAX - 2 * MIB + 1),
                    region_size: 4 * MIB,
                    block_size: 2 * MIB,
                    slot_size: 4 * MIB,
                },
                &host,
            ),
            Err(VirtioMemConfigError::RangeOverflow {
                base: Gpa::new(u64::MAX - 2 * MIB + 1),
                region_size: 4 * MIB,
            })
        );

        // 8. TooManySlots
        let tight = HostGeometry {
            slot_budget: 2,
            ..host
        };
        assert_eq!(
            validate_virtio_mem_config(
                &VirtioMemConfig {
                    base: Gpa::new(0),
                    region_size: 10 * MIB,
                    block_size: 2 * MIB,
                    slot_size: 4 * MIB,
                },
                &tight,
            ),
            Err(VirtioMemConfigError::TooManySlots {
                needed: 3,
                budget: 2,
            })
        );
    }

    proptest! {
        #[test]
        fn valid_geometry_partitions_region_and_blocks_exactly(
            host_page_shift in 12u32..=16,
            block_extra_shift in 0u32..=3,
            slot_word_mult in 1u64..=4,
            region_word_mult in 1u64..=12,
            base_blocks in 0u64..=100,
        ) {
            let host_page = Pow2::new(1u64 << host_page_shift).unwrap();
            let word_align = host_page.get() * 64;
            // Choose block_size >= word_align so both regular and tail slots are always word-aligned.
            let block_size = word_align << block_extra_shift;
            let slot_size = block_size * slot_word_mult;
            let region_size = block_size * region_word_mult;
            let base = Gpa::new(base_blocks * block_size);

            let cfg = VirtioMemConfig {
                base,
                region_size,
                block_size,
                slot_size,
            };
            let host = HostGeometry {
                host_page_size: host_page,
                backing_page_size: host_page,
                arch_min_block_size: host_page,
                slot_budget: 64,
            };
            let geom = validate_virtio_mem_config(&cfg, &host).unwrap();

            // Slots are contiguous head-to-tail and cover the entire region exactly.
            let slots: Vec<GpaRange> = (0..geom.slot_count)
                .map(|i| geom.slot_range(i).unwrap())
                .collect();
            prop_assert!(!slots.is_empty());
            prop_assert_eq!(slots[0].start(), geom.range.start());
            prop_assert_eq!(slots.last().unwrap().last(), geom.range.last());
            for pair in slots.windows(2) {
                prop_assert_eq!(pair[0].last().checked_add(1), Some(pair[1].start()));
            }
            let total_slot_bytes: u64 = slots.iter().map(GpaRange::len).sum();
            prop_assert_eq!(total_slot_bytes, geom.range.len());

            // Every block belongs to exactly one slot, and slot block ranges partition 0..block_count.
            let mut next_block = 0u64;
            for (slot_idx, slot) in slots.iter().enumerate() {
                let s = u32::try_from(slot_idx).unwrap();
                let blocks = geom.blocks_in_slot(s);
                prop_assert_eq!(blocks.start, next_block);
                prop_assert!(blocks.start < blocks.end);
                for b in blocks.clone() {
                    let br = geom.block_range(b).unwrap();
                    prop_assert!(slot.contains_range(&br));
                    prop_assert_eq!(geom.slot_of_block(b), Some(s));
                }
                next_block = blocks.end;
            }
            prop_assert_eq!(next_block, geom.block_count);
        }
    }
}
