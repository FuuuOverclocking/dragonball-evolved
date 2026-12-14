//! Pure PVH boot-info (`hvm_start_info`) and memory-map table encoding for x86_64.
//!
//! Binary layouts follow the Xen PVH ABI (`xen/include/public/arch-x86/hvm/start_info.h`, version
//! 1) and are encoded explicitly in little-endian byte order with zero `unsafe`.

use linux_loader::start_info::{
    XEN_HVM_MEMMAP_TYPE_RAM, XEN_HVM_MEMMAP_TYPE_RESERVED, XEN_HVM_START_MAGIC_VALUE,
};
use memory::{MemoryMap, RegionKind};
use primitive::Gpa;

use crate::arch::x86_64::layout::{EBDA_START, HIGH_MEM_START};

/// Encoded byte length of Xen PVH `hvm_start_info` (version 1).
pub(crate) const START_INFO_SIZE: usize = 56;

/// Encoded byte length of one Xen PVH `hvm_memmap_table_entry`.
pub(crate) const MEMMAP_ENTRY_SIZE: usize = 24;

/// Xen PVH memory-map entry classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MemmapKind {
    Ram,
    Reserved,
}

impl MemmapKind {
    const fn raw_type(self) -> u32 {
        match self {
            Self::Ram => XEN_HVM_MEMMAP_TYPE_RAM,
            Self::Reserved => XEN_HVM_MEMMAP_TYPE_RESERVED,
        }
    }
}

/// Pure representation of one Xen PVH memory-map table entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MemmapEntry {
    pub addr: u64,
    pub size: u64,
    pub kind: MemmapKind,
}

/// Derives the ordered PVH guest memory map from `map`'s `Ram` regions.
///
/// Any `Ram` region covering `[EBDA_START, HIGH_MEM_START)` is split into RAM below `EBDA_START`,
/// a `Reserved` entry for `[EBDA_START, HIGH_MEM_START)`, and RAM above `HIGH_MEM_START`. MMIO
/// holes are omitted.
pub(crate) fn build_memmap(map: &MemoryMap) -> Vec<MemmapEntry> {
    let ebda = EBDA_START.raw();
    let high = HIGH_MEM_START.raw();
    let mut entries = Vec::new();

    for (range, record) in map.regions() {
        if record.kind != RegionKind::Ram {
            continue;
        }
        let start = range.start().raw();
        let len = range.len();
        if start <= ebda && range.last().raw() >= high - 1 {
            if start < ebda {
                entries.push(MemmapEntry {
                    addr: start,
                    size: ebda - start,
                    kind: MemmapKind::Ram,
                });
            }
            entries.push(MemmapEntry {
                addr: ebda,
                size: high - ebda,
                kind: MemmapKind::Reserved,
            });
            let after_len = len - (high - start);
            if after_len > 0 {
                entries.push(MemmapEntry {
                    addr: high,
                    size: after_len,
                    kind: MemmapKind::Ram,
                });
            }
        } else {
            entries.push(MemmapEntry {
                addr: start,
                size: len,
                kind: MemmapKind::Ram,
            });
        }
    }

    entries
}

/// Encodes a version-1 `hvm_start_info` struct in little-endian byte order.
///
/// Field order follows `xen/include/public/arch-x86/hvm/start_info.h`:
/// - `0..4`: `magic` (`0x336ec578`)
/// - `4..8`: `version` (`1`)
/// - `8..12`: `flags` (`0`)
/// - `12..16`: `nr_modules` (`0`)
/// - `16..24`: `modlist_paddr` (`0`)
/// - `24..32`: `cmdline_paddr`
/// - `32..40`: `rsdp_paddr` (`0`)
/// - `40..48`: `memmap_paddr`
/// - `48..52`: `memmap_entries`
/// - `52..56`: `reserved` (`0`)
pub(crate) fn encode_start_info(
    cmdline: Gpa,
    memmap: Gpa,
    memmap_entries: u32,
) -> [u8; START_INFO_SIZE] {
    let mut buf = [0u8; START_INFO_SIZE];
    buf[0..4].copy_from_slice(&XEN_HVM_START_MAGIC_VALUE.to_le_bytes());
    buf[4..8].copy_from_slice(&1u32.to_le_bytes());
    buf[24..32].copy_from_slice(&cmdline.raw().to_le_bytes());
    buf[40..48].copy_from_slice(&memmap.raw().to_le_bytes());
    buf[48..52].copy_from_slice(&memmap_entries.to_le_bytes());
    buf
}

/// Encodes `hvm_memmap_table_entry` records in little-endian byte order.
///
/// Each 24-byte record follows `xen/include/public/arch-x86/hvm/start_info.h`:
/// `addr: u64`, `size: u64`, `type: u32`, `reserved: u32` (`0`).
pub(crate) fn encode_memmap(entries: &[MemmapEntry]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(entries.len() * MEMMAP_ENTRY_SIZE);
    for entry in entries {
        buf.extend_from_slice(&entry.addr.to_le_bytes());
        buf.extend_from_slice(&entry.size.to_le_bytes());
        buf.extend_from_slice(&entry.kind.raw_type().to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
    }
    buf
}

#[cfg(test)]
mod tests {
    use std::mem::{offset_of, size_of};

    use linux_loader::start_info::{
        XEN_HVM_MEMMAP_TYPE_RAM, XEN_HVM_MEMMAP_TYPE_RESERVED, XEN_HVM_START_MAGIC_VALUE,
        hvm_memmap_table_entry, hvm_start_info,
    };
    use primitive::Pow2;

    use super::{
        MEMMAP_ENTRY_SIZE, MemmapEntry, MemmapKind, START_INFO_SIZE, build_memmap, encode_memmap,
        encode_start_info,
    };
    use crate::arch::x86_64::layout::{
        CMDLINE_START, EBDA_START, HIGH_MEM_START, MEMMAP_START, RAM_64BIT_START,
    };
    use crate::arch::x86_64::memory::plan_guest_ram;

    const PAGE_4K: Pow2 = Pow2::new(4096).unwrap();
    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;

    #[test]
    fn build_memmap_256_mib_splits_ebda_window() {
        let size = 256 * MIB;
        let map = plan_guest_ram(size, PAGE_4K).unwrap();
        let entries = build_memmap(&map);

        assert_eq!(
            entries,
            vec![
                MemmapEntry {
                    addr: 0,
                    size: EBDA_START.raw(),
                    kind: MemmapKind::Ram,
                },
                MemmapEntry {
                    addr: EBDA_START.raw(),
                    size: HIGH_MEM_START.raw() - EBDA_START.raw(),
                    kind: MemmapKind::Reserved,
                },
                MemmapEntry {
                    addr: HIGH_MEM_START.raw(),
                    size: size - HIGH_MEM_START.raw(),
                    kind: MemmapKind::Ram,
                },
            ]
        );
    }

    #[test]
    fn build_memmap_4_gib_includes_high_ram_entry() {
        let size = 4 * GIB;
        let map = plan_guest_ram(size, PAGE_4K).unwrap();
        let entries = build_memmap(&map);

        assert_eq!(
            entries,
            vec![
                MemmapEntry {
                    addr: 0,
                    size: EBDA_START.raw(),
                    kind: MemmapKind::Ram,
                },
                MemmapEntry {
                    addr: EBDA_START.raw(),
                    size: HIGH_MEM_START.raw() - EBDA_START.raw(),
                    kind: MemmapKind::Reserved,
                },
                MemmapEntry {
                    addr: HIGH_MEM_START.raw(),
                    size: 3 * GIB - HIGH_MEM_START.raw(),
                    kind: MemmapKind::Ram,
                },
                MemmapEntry {
                    addr: RAM_64BIT_START.raw(),
                    size: GIB,
                    kind: MemmapKind::Ram,
                },
            ]
        );
    }

    #[test]
    fn encode_start_info_matches_xen_abi_offsets() {
        let bytes = encode_start_info(CMDLINE_START, MEMMAP_START, 3);
        let u32_at = |off: usize| u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap());
        let u64_at = |off: usize| u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap());

        assert_eq!(u32_at(0), XEN_HVM_START_MAGIC_VALUE);
        assert_eq!(u32_at(4), 1);
        assert_eq!(u32_at(8), 0);
        assert_eq!(u32_at(12), 0);
        assert_eq!(u64_at(16), 0);
        assert_eq!(u64_at(24), CMDLINE_START.raw());
        assert_eq!(u64_at(32), 0);
        assert_eq!(u64_at(40), MEMMAP_START.raw());
        assert_eq!(u32_at(48), 3);
        assert_eq!(u32_at(52), 0);
    }

    #[test]
    fn encode_memmap_matches_xen_abi_layout() {
        let entries = [
            MemmapEntry {
                addr: 0,
                size: EBDA_START.raw(),
                kind: MemmapKind::Ram,
            },
            MemmapEntry {
                addr: EBDA_START.raw(),
                size: HIGH_MEM_START.raw() - EBDA_START.raw(),
                kind: MemmapKind::Reserved,
            },
        ];
        let bytes = encode_memmap(&entries);
        assert_eq!(bytes.len(), 2 * MEMMAP_ENTRY_SIZE);

        assert_eq!(u64::from_le_bytes(bytes[0..8].try_into().unwrap()), 0);
        assert_eq!(
            u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
            EBDA_START.raw()
        );
        assert_eq!(
            u32::from_le_bytes(bytes[16..20].try_into().unwrap()),
            XEN_HVM_MEMMAP_TYPE_RAM
        );
        assert_eq!(u32::from_le_bytes(bytes[20..24].try_into().unwrap()), 0);

        let second = &bytes[MEMMAP_ENTRY_SIZE..];
        assert_eq!(
            u64::from_le_bytes(second[0..8].try_into().unwrap()),
            EBDA_START.raw()
        );
        assert_eq!(
            u64::from_le_bytes(second[8..16].try_into().unwrap()),
            HIGH_MEM_START.raw() - EBDA_START.raw()
        );
        assert_eq!(
            u32::from_le_bytes(second[16..20].try_into().unwrap()),
            XEN_HVM_MEMMAP_TYPE_RESERVED
        );
        assert_eq!(u32::from_le_bytes(second[20..24].try_into().unwrap()), 0);
    }

    #[test]
    fn encoded_sizes_and_offsets_match_linux_loader_abi_structs() {
        assert_eq!(size_of::<hvm_start_info>(), START_INFO_SIZE);
        assert_eq!(offset_of!(hvm_start_info, magic), 0);
        assert_eq!(offset_of!(hvm_start_info, version), 4);
        assert_eq!(offset_of!(hvm_start_info, flags), 8);
        assert_eq!(offset_of!(hvm_start_info, nr_modules), 12);
        assert_eq!(offset_of!(hvm_start_info, modlist_paddr), 16);
        assert_eq!(offset_of!(hvm_start_info, cmdline_paddr), 24);
        assert_eq!(offset_of!(hvm_start_info, rsdp_paddr), 32);
        assert_eq!(offset_of!(hvm_start_info, memmap_paddr), 40);
        assert_eq!(offset_of!(hvm_start_info, memmap_entries), 48);
        assert_eq!(offset_of!(hvm_start_info, reserved), 52);

        assert_eq!(size_of::<hvm_memmap_table_entry>(), MEMMAP_ENTRY_SIZE);
        assert_eq!(offset_of!(hvm_memmap_table_entry, addr), 0);
        assert_eq!(offset_of!(hvm_memmap_table_entry, size), 8);
        assert_eq!(offset_of!(hvm_memmap_table_entry, type_), 16);
        assert_eq!(offset_of!(hvm_memmap_table_entry, reserved), 20);
    }
}
