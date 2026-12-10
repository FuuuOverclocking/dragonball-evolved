//! Pure Intel MultiProcessor Specification 1.4 table encoder (zero `unsafe`).
//!
//! Placed at `MPTABLE_START_GPA` (`0xf0000`), which Linux's `default_find_smp_config` scans when
//! ACPI RSDP is absent (`rsdp_paddr == 0`), allowing SMP bring-up and IOAPIC IRQ routing before
//! the `acpi` crate lands.

use crate::arch::x86_64::layout::{
    IOAPIC_PHYS_BASE, LAPIC_PHYS_BASE, MPTABLE_MAX_SIZE, MPTABLE_START_GPA,
};

const MP_FLOATING_LEN: usize = 16;
const MP_HEADER_LEN: usize = 44;
const MP_TYPE_PROCESSOR: u8 = 0;
const MP_TYPE_BUS: u8 = 1;
const MP_TYPE_IOAPIC: u8 = 2;
const MP_TYPE_IO_INT: u8 = 3;
const MP_TYPE_LOCAL_INT: u8 = 4;

const CPU_ENABLED: u8 = 0x01;
const CPU_BOOTPROCESSOR: u8 = 0x02;
const APIC_VERSION: u8 = 0x14;
const CPU_STEPPING: u32 = 0x0000_0600;
const CPU_FEATURES_APIC_FPU: u32 = 0x0000_0201;

const IOAPIC_USABLE: u8 = 0x01;
const IRQ_TYPE_INT: u8 = 0;
const IRQ_TYPE_NMI: u8 = 1;
const IRQ_TYPE_EXTINT: u8 = 3;
const IRQ_DEST_ALL_LAPICS: u8 = 0xff;
const LEGACY_ISA_IRQS: u8 = 16;

/// Errors returned while encoding the MP table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum MpTableError {
    #[error("vCPU count {0} out of MP table range (1..=254)")]
    InvalidCpuCount(u8),
    #[error("encoded MP table size {0} exceeds 64 KiB BIOS window")]
    TooLarge(usize),
}

/// Encodes an Intel MP 1.4 Floating Pointer (`_MP_`) immediately followed by its Configuration
/// Table (`PCMP`) targeting `MPTABLE_START_GPA`.
///
/// The 16 legacy ISA interrupt entries use identity mapping (`irq i -> IOAPIC pin i`), matching
/// KVM's `kvm_setup_default_ioapic_and_pic_routing` (`linux/arch/x86/kvm/irq.c`).
pub(crate) fn encode_mptable(num_cpus: u8) -> Result<Vec<u8>, MpTableError> {
    if num_cpus == 0 || num_cpus > 254 {
        return Err(MpTableError::InvalidCpuCount(num_cpus));
    }

    let ioapic_id = num_cpus;
    let mpc_phys_addr = u32::try_from(MPTABLE_START_GPA.raw() + MP_FLOATING_LEN as u64)
        .expect("MP table GPA fits in u32");

    // 1. Floating pointer structure (16 bytes).
    let mut out = Vec::with_capacity(512 + usize::from(num_cpus) * 20);
    out.extend_from_slice(b"_MP_");
    out.extend_from_slice(&mpc_phys_addr.to_le_bytes());
    out.push(1); // length in 16-byte paragraphs
    out.push(4); // MP spec 1.4
    out.push(0); // checksum placeholder at offset 10
    out.extend_from_slice(&[0u8; 5]); // feature bytes
    debug_assert_eq!(out.len(), MP_FLOATING_LEN);
    out[10] = twos_complement_checksum(&out[..MP_FLOATING_LEN]);

    // 2. Configuration table header (44 bytes).
    let header_start = out.len();
    out.extend_from_slice(b"PCMP");
    out.extend_from_slice(&0u16.to_le_bytes()); // base table length placeholder
    out.push(4); // spec rev 1.4
    out.push(0); // checksum placeholder at header_start + 7
    out.extend_from_slice(b"DRAGONBL"); // 8-byte OEM ID
    out.extend_from_slice(b"EVOLVED     "); // 12-byte product ID
    out.extend_from_slice(&0u32.to_le_bytes()); // OEM table ptr
    out.extend_from_slice(&0u16.to_le_bytes()); // OEM table size
    out.extend_from_slice(&0u16.to_le_bytes()); // entry count placeholder
    out.extend_from_slice(&LAPIC_PHYS_BASE.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // extended table length
    out.push(0); // extended table checksum
    out.push(0); // reserved
    debug_assert_eq!(out.len() - header_start, MP_HEADER_LEN);

    let mut entry_count: u16 = 0;

    // Processor entries (20 bytes each).
    for cpu_id in 0..num_cpus {
        let flags = CPU_ENABLED | if cpu_id == 0 { CPU_BOOTPROCESSOR } else { 0 };
        out.push(MP_TYPE_PROCESSOR);
        out.push(cpu_id);
        out.push(APIC_VERSION);
        out.push(flags);
        out.extend_from_slice(&CPU_STEPPING.to_le_bytes());
        out.extend_from_slice(&CPU_FEATURES_APIC_FPU.to_le_bytes());
        out.extend_from_slice(&[0u8; 8]); // reserved
        entry_count += 1;
    }

    // ISA bus entry (8 bytes).
    out.push(MP_TYPE_BUS);
    out.push(0); // bus ID 0
    out.extend_from_slice(b"ISA   ");
    entry_count += 1;

    // IOAPIC entry (8 bytes).
    out.push(MP_TYPE_IOAPIC);
    out.push(ioapic_id);
    out.push(APIC_VERSION);
    out.push(IOAPIC_USABLE);
    out.extend_from_slice(&IOAPIC_PHYS_BASE.to_le_bytes());
    entry_count += 1;

    // Legacy ISA IRQ 0..15 -> IOAPIC pin 0..15 (8 bytes each).
    for irq in 0..LEGACY_ISA_IRQS {
        out.push(MP_TYPE_IO_INT);
        out.push(IRQ_TYPE_INT);
        out.extend_from_slice(&0u16.to_le_bytes()); // conforms to ISA bus default
        out.push(0); // source bus ID
        out.push(irq); // source bus IRQ
        out.push(ioapic_id);
        out.push(irq);
        entry_count += 1;
    }

    // Local interrupt entries: LINT0 = ExtINT, LINT1 = NMI (8 bytes each).
    for (irq_type, lint_pin) in [(IRQ_TYPE_EXTINT, 0u8), (IRQ_TYPE_NMI, 1u8)] {
        out.push(MP_TYPE_LOCAL_INT);
        out.push(irq_type);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.push(0); // source bus ID
        out.push(0); // source bus IRQ
        out.push(IRQ_DEST_ALL_LAPICS);
        out.push(lint_pin);
        entry_count += 1;
    }

    if out.len() > MPTABLE_MAX_SIZE {
        return Err(MpTableError::TooLarge(out.len()));
    }

    let base_len =
        u16::try_from(out.len() - header_start).map_err(|_| MpTableError::TooLarge(out.len()))?;
    out[header_start + 4..header_start + 6].copy_from_slice(&base_len.to_le_bytes());
    out[header_start + 34..header_start + 36].copy_from_slice(&entry_count.to_le_bytes());
    out[header_start + 7] = twos_complement_checksum(&out[header_start..]);

    Ok(out)
}

fn twos_complement_checksum(bytes: &[u8]) -> u8 {
    let sum = bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    (!sum).wrapping_add(1)
}

#[cfg(test)]
mod tests {
    use super::{MP_FLOATING_LEN, MpTableError, encode_mptable};

    #[test]
    fn encodes_valid_checksums_from_1_to_254_cpus() {
        for cpus in [1u8, 2, 16, 254] {
            let bytes = encode_mptable(cpus).unwrap();
            assert_eq!(&bytes[0..4], b"_MP_");
            assert_eq!(&bytes[MP_FLOATING_LEN..MP_FLOATING_LEN + 4], b"PCMP");

            let fp_sum = bytes[..MP_FLOATING_LEN]
                .iter()
                .fold(0u8, |acc, &b| acc.wrapping_add(b));
            assert_eq!(fp_sum, 0);

            let table_sum = bytes[MP_FLOATING_LEN..]
                .iter()
                .fold(0u8, |acc, &b| acc.wrapping_add(b));
            assert_eq!(table_sum, 0);
        }

        assert_eq!(encode_mptable(0), Err(MpTableError::InvalidCpuCount(0)));
        assert_eq!(encode_mptable(255), Err(MpTableError::InvalidCpuCount(255)));
    }
}
