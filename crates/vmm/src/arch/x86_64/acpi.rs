//! Minimal x86_64 ACPI 6.x table encoders (hardware-reduced profile) and thin boot-memory writer.
//!
//! All binary tables are encoded explicitly in little-endian byte order with zero `unsafe`; the AML
//! in the DSDT comes from `acpi_tables`.

use std::num::NonZeroU8;

use acpi_tables::Aml;
use acpi_tables::aml::{
    AddressSpace, AddressSpaceCacheable, Device, EISAName, Interrupt, Memory32Fixed, Method, Name,
    Notify, Package, Path, ResourceTemplate, Scope, ZERO,
};
use pci::Ecam;
use primitive::{Gpa, GpaRange, PioPort};
use vm_memory::{Bytes, GuestAddress, GuestMemoryBackend, GuestMemoryError};

use crate::arch::x86_64::layout::{ACPI_TABLES_START, IOAPIC_START, LAPIC_START, RSDP_START};
use crate::devices::power::{
    POWER_BUTTON_GSI, S5_SLEEP_TYPE, SLEEP_CONTROL_PORT, SLEEP_STATUS_PORT,
};

const OEM_ID: [u8; 6] = *b"DRGNBL";
const CREATOR_ID: [u8; 4] = *b"DBEV";
const CREATOR_REVISION: u32 = 1;
const OEM_REVISION: u32 = 0;
const HYPERVISOR_VENDOR_ID: [u8; 8] = *b"DRGNBLVM";

const SDT_HEADER_LEN: usize = 36;
const RSDP_LEN: usize = 36;
const RSDP_V1_LEN: usize = 20;

const FADT_LEN: usize = 276;
const FADT_IAPC_BOOT_ARCH_OFF: usize = 109;
const FADT_FLAGS_OFF: usize = 112;
const FADT_MINOR_VERSION_OFF: usize = 131;
const FADT_X_DSDT_OFF: usize = 140;
const FADT_SLEEP_CONTROL_OFF: usize = 244;
const FADT_SLEEP_STATUS_OFF: usize = 256;
const FADT_HYPERVISOR_VENDOR_ID_OFF: usize = 268;

const FADT_IAPC_VGA_NOT_PRESENT: u16 = 1 << 2;
const FADT_IAPC_CMOS_RTC_NOT_PRESENT: u16 = 1 << 5;
const FADT_F_PWR_BUTTON: u32 = 1 << 4;
const FADT_F_SLP_BUTTON: u32 = 1 << 5;
const FADT_F_HW_REDUCED_ACPI: u32 = 1 << 20;
const FADT_MINOR_VERSION: u8 = 5;

const MADT_LAPIC_TYPE: u8 = 0;
const MADT_LAPIC_LEN: u8 = 8;
const MADT_LAPIC_ENABLED: u32 = 1;
const MADT_IOAPIC_TYPE: u8 = 1;
const MADT_IOAPIC_LEN: u8 = 12;

/// What a device is notified with when it has been pressed, if it is a button.
const NOTIFY_PRESSED: u8 = 0x80;

/// PCI segment the only host bridge is in.
const PCI_SEGMENT: u16 = 0;

/// Maximum vCPU count representable with 8-bit xAPIC IDs in MADT type-0 entries (`0xff` is broadcast).
pub(crate) const MAX_XAPIC_VCPUS: u8 = 254;

/// Errors returned while planning ACPI tables.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum AcpiError {
    #[error("{requested} vCPUs exceed the xAPIC MADT limit of {max}")]
    TooManyVcpus { requested: u8, max: u8 },
}

/// Immutable placement record of all ACPI SDT tables and the RSDP address/bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AcpiTables {
    pub rsdp: Gpa,
    pub tables: Vec<(Gpa, Vec<u8>)>,
    rsdp_bytes: [u8; RSDP_LEN],
}

fn checksum(bytes: &[u8]) -> u8 {
    let sum = bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    0u8.wrapping_sub(sum)
}

fn sdt(signature: [u8; 4], revision: u8, oem_table_id: [u8; 8], body: &[u8]) -> Vec<u8> {
    let total_len = SDT_HEADER_LEN + body.len();
    let total_u32 = u32::try_from(total_len).expect("ACPI SDT length fits in u32");
    let mut table = Vec::with_capacity(total_len);
    table.extend_from_slice(&signature);
    table.extend_from_slice(&total_u32.to_le_bytes());
    table.push(revision);
    table.push(0); // checksum placeholder at offset 9
    table.extend_from_slice(&OEM_ID);
    table.extend_from_slice(&oem_table_id);
    table.extend_from_slice(&OEM_REVISION.to_le_bytes());
    table.extend_from_slice(&CREATOR_ID);
    table.extend_from_slice(&CREATOR_REVISION.to_le_bytes());
    table.extend_from_slice(body);
    table[9] = checksum(&table);
    table
}

/// The PCI host bridge, as the ACPI tables describe it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PciHostWindows {
    pub ecam: Ecam,
    /// Where the guest may place 32-bit BARs.
    pub mmio32: GpaRange,
}

fn below_4_gib(addr: Gpa) -> u32 {
    u32::try_from(addr.raw()).expect("PCI windows lie below 4 GiB")
}

/// Encodes a DSDT with the PCI host bridge, the reservation of its ECAM window, the power button
/// and what it takes to power off.
///
/// Linux before 6.10 finds no PCI device without the reservation. It also cannot reach
/// configuration space while it loads this table, so nothing here may access it.
pub(crate) fn encode_dsdt(pci: &PciHostWindows) -> Vec<u8> {
    let buses = AddressSpace::new_bus_number(0, u16::from(pci.ecam.last_bus()));
    let mmio32 = AddressSpace::new_memory(
        AddressSpaceCacheable::NotCacheable,
        true,
        below_4_gib(pci.mmio32.start()),
        below_4_gib(pci.mmio32.last()),
        None,
    );
    let ecam = pci.ecam.range();
    let ecam_len = u32::try_from(ecam.len()).expect("the ECAM window is at most 256 MiB");
    let ecam = Memory32Fixed::new(true, below_4_gib(ecam.start()), ecam_len);

    // Edge-triggered, active high and not shared.
    let button = Interrupt::new(true, true, false, false, POWER_BUTTON_GSI.raw());

    let mut aml = Vec::new();
    // One statement, because the parts borrow each other.
    Scope::new(
        "\\_SB_".into(),
        vec![
            &Device::new(
                "PCI0".into(),
                vec![
                    &Name::new("_HID".into(), &EISAName::new("PNP0A08")),
                    &Name::new("_CID".into(), &EISAName::new("PNP0A03")),
                    &Name::new("_SEG".into(), &PCI_SEGMENT),
                    &Name::new("_BBN".into(), &ZERO),
                    &Name::new("_UID".into(), &ZERO),
                    &Name::new("_CRS".into(), &ResourceTemplate::new(vec![&buses, &mmio32])),
                ],
            ),
            &Device::new(
                "PRES".into(),
                vec![
                    &Name::new("_HID".into(), &EISAName::new("PNP0C02")),
                    &Name::new("_UID".into(), &ZERO),
                    &Name::new("_CRS".into(), &ResourceTemplate::new(vec![&ecam])),
                ],
            ),
            &Device::new(
                "PWRB".into(),
                vec![
                    &Name::new("_HID".into(), &EISAName::new("PNP0C0C")),
                    &Name::new("_UID".into(), &ZERO),
                ],
            ),
            // The generic event device turns interrupts into notifications. This is its only one.
            &Device::new(
                "GED_".into(),
                vec![
                    &Name::new("_HID".into(), &"ACPI0013"),
                    &Name::new("_UID".into(), &ZERO),
                    &Name::new("_CRS".into(), &ResourceTemplate::new(vec![&button])),
                    &Method::new(
                        "_EVT".into(),
                        1,
                        true,
                        vec![&Notify::new(&Path::new("\\_SB_.PWRB"), &NOTIFY_PRESSED)],
                    ),
                ],
            ),
        ],
    )
    .to_aml_bytes(&mut aml);
    Name::new("\\_S5_".into(), &Package::new(vec![&S5_SLEEP_TYPE])).to_aml_bytes(&mut aml);
    sdt(*b"DSDT", 2, *b"DBEVDSDT", &aml)
}

/// Encodes an MCFG that has the guest reach PCI configuration space through `ecam`.
pub(crate) fn encode_mcfg(ecam: &Ecam) -> Vec<u8> {
    let mut body = vec![0; 8]; // reserved
    body.extend_from_slice(&ecam.range().start().raw().to_le_bytes());
    body.extend_from_slice(&PCI_SEGMENT.to_le_bytes());
    body.extend_from_slice(&[0, ecam.last_bus()]);
    body.extend_from_slice(&[0; 4]); // reserved
    sdt(*b"MCFG", 1, *b"DBEVMCFG", &body)
}

/// Encodes the generic address structure of a one-byte I/O port.
fn byte_register(port: PioPort) -> [u8; 12] {
    const SYSTEM_IO: u8 = 1;
    const BYTE_ACCESS: u8 = 1;
    let mut buf = [0; 12];
    buf[..4].copy_from_slice(&[SYSTEM_IO, 8, 0, BYTE_ACCESS]);
    buf[4..].copy_from_slice(&u64::from(port.raw()).to_le_bytes());
    buf
}

/// Encodes an ACPI 6.5 hardware-reduced FADT pointing to `dsdt` via `X_DSDT`.
pub(crate) fn encode_fadt(dsdt: Gpa) -> Vec<u8> {
    let mut body = vec![0u8; FADT_LEN - SDT_HEADER_LEN];
    let rel = |abs: usize| abs - SDT_HEADER_LEN;

    // Unclaimed CMOS ports read as 0xff, which a guest takes for an RTC update that never ends and
    // polls until it times out.
    let boot_arch = FADT_IAPC_VGA_NOT_PRESENT | FADT_IAPC_CMOS_RTC_NOT_PRESENT;
    body[rel(FADT_IAPC_BOOT_ARCH_OFF)..rel(FADT_IAPC_BOOT_ARCH_OFF) + 2]
        .copy_from_slice(&boot_arch.to_le_bytes());
    let flags = FADT_F_HW_REDUCED_ACPI | FADT_F_PWR_BUTTON | FADT_F_SLP_BUTTON;
    body[rel(FADT_FLAGS_OFF)..rel(FADT_FLAGS_OFF) + 4].copy_from_slice(&flags.to_le_bytes());
    body[rel(FADT_MINOR_VERSION_OFF)] = FADT_MINOR_VERSION;
    body[rel(FADT_X_DSDT_OFF)..rel(FADT_X_DSDT_OFF) + 8].copy_from_slice(&dsdt.raw().to_le_bytes());
    for (offset, port) in [
        (FADT_SLEEP_CONTROL_OFF, SLEEP_CONTROL_PORT),
        (FADT_SLEEP_STATUS_OFF, SLEEP_STATUS_PORT),
    ] {
        body[rel(offset)..rel(offset) + 12].copy_from_slice(&byte_register(port));
    }
    body[rel(FADT_HYPERVISOR_VENDOR_ID_OFF)..rel(FADT_HYPERVISOR_VENDOR_ID_OFF) + 8]
        .copy_from_slice(&HYPERVISOR_VENDOR_ID);

    sdt(*b"FACP", 6, *b"DBEVFACP", &body)
}

/// Encodes an ACPI MADT describing one IOAPIC and `vcpu_count` enabled Local APICs.
///
/// Precondition: `vcpu_count.get() <= MAX_XAPIC_VCPUS`.
pub(crate) fn encode_madt(vcpu_count: NonZeroU8) -> Vec<u8> {
    let n = vcpu_count.get();
    debug_assert!(n <= MAX_XAPIC_VCPUS);

    let lapic_addr = u32::try_from(LAPIC_START.raw()).expect("LAPIC address fits in u32");
    let ioapic_addr = u32::try_from(IOAPIC_START.raw()).expect("IOAPIC address fits in u32");

    let mut body = Vec::with_capacity(8 + usize::from(MADT_IOAPIC_LEN) + usize::from(n) * 8);
    body.extend_from_slice(&lapic_addr.to_le_bytes());
    body.extend_from_slice(&0u32.to_le_bytes()); // flags = 0 (no dual-8259 legacy PIC)

    // IOAPIC (type 1, length 12, id 0, GSI base 0).
    body.extend_from_slice(&[MADT_IOAPIC_TYPE, MADT_IOAPIC_LEN, 0, 0]);
    body.extend_from_slice(&ioapic_addr.to_le_bytes());
    body.extend_from_slice(&0u32.to_le_bytes());

    // Processor Local APIC entries (type 0, length 8, uid = apic_id = i).
    for i in 0..n {
        body.extend_from_slice(&[MADT_LAPIC_TYPE, MADT_LAPIC_LEN, i, i]);
        body.extend_from_slice(&MADT_LAPIC_ENABLED.to_le_bytes());
    }

    sdt(*b"APIC", 6, *b"DBEVAPIC", &body)
}

/// Encodes an ACPI XSDT referencing the given SDT guest physical addresses.
pub(crate) fn encode_xsdt(entries: &[Gpa]) -> Vec<u8> {
    let mut body = Vec::with_capacity(entries.len() * 8);
    for addr in entries {
        body.extend_from_slice(&addr.raw().to_le_bytes());
    }
    sdt(*b"XSDT", 1, *b"DBEVXSDT", &body)
}

/// Encodes an ACPI 2.0+ RSDP pointing to `xsdt`.
pub(crate) fn encode_rsdp(xsdt: Gpa) -> [u8; RSDP_LEN] {
    let mut buf = [0u8; RSDP_LEN];
    buf[0..8].copy_from_slice(b"RSD PTR ");
    buf[9..15].copy_from_slice(&OEM_ID);
    buf[15] = 2; // ACPI 2.0+ revision
    buf[20..24].copy_from_slice(&(RSDP_LEN as u32).to_le_bytes());
    buf[24..32].copy_from_slice(&xsdt.raw().to_le_bytes());
    buf[8] = checksum(&buf[..RSDP_V1_LEN]);
    buf[32] = checksum(&buf);
    buf
}

const fn align_up_8(addr: u64) -> u64 {
    (addr + 7) & !7
}

/// Plans and encodes DSDT, FADT, MADT, MCFG, XSDT, and RSDP into `[ACPI_TABLES_START, RSDP_START)`.
pub(crate) fn build_acpi_tables(
    vcpu_count: NonZeroU8,
    pci: &PciHostWindows,
) -> Result<AcpiTables, AcpiError> {
    if vcpu_count.get() > MAX_XAPIC_VCPUS {
        return Err(AcpiError::TooManyVcpus {
            requested: vcpu_count.get(),
            max: MAX_XAPIC_VCPUS,
        });
    }

    let mut cursor = ACPI_TABLES_START.raw();
    let mut place = |bytes: Vec<u8>, out: &mut Vec<(Gpa, Vec<u8>)>| -> Gpa {
        let addr = Gpa::new(cursor);
        cursor = align_up_8(cursor + bytes.len() as u64);
        out.push((addr, bytes));
        addr
    };

    let mut tables = Vec::with_capacity(5);
    let dsdt = place(encode_dsdt(pci), &mut tables);
    let fadt = place(encode_fadt(dsdt), &mut tables);
    let madt = place(encode_madt(vcpu_count), &mut tables);
    let mcfg = place(encode_mcfg(&pci.ecam), &mut tables);
    let xsdt = place(encode_xsdt(&[fadt, madt, mcfg]), &mut tables);
    debug_assert!(cursor <= RSDP_START.raw());

    Ok(AcpiTables {
        rsdp: RSDP_START,
        tables,
        rsdp_bytes: encode_rsdp(xsdt),
    })
}

/// Writes all planned ACPI SDTs and the RSDP into guest RAM during single-threaded boot setup.
pub(crate) fn write_acpi_tables<M: GuestMemoryBackend>(
    mem: &M,
    tables: &AcpiTables,
) -> Result<(), GuestMemoryError> {
    for (addr, bytes) in &tables.tables {
        mem.write_slice(bytes, GuestAddress(addr.raw()))?;
    }
    mem.write_slice(&tables.rsdp_bytes, GuestAddress(tables.rsdp.raw()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU8;

    use pci::Ecam;
    use primitive::GpaRange;

    use super::{
        AcpiError, FADT_F_HW_REDUCED_ACPI, FADT_F_PWR_BUTTON, FADT_F_SLP_BUTTON, FADT_FLAGS_OFF,
        FADT_HYPERVISOR_VENDOR_ID_OFF, FADT_IAPC_BOOT_ARCH_OFF, FADT_IAPC_CMOS_RTC_NOT_PRESENT,
        FADT_IAPC_VGA_NOT_PRESENT, FADT_LEN, FADT_MINOR_VERSION, FADT_MINOR_VERSION_OFF,
        FADT_X_DSDT_OFF, HYPERVISOR_VENDOR_ID, MAX_XAPIC_VCPUS, PciHostWindows, RSDP_V1_LEN,
        build_acpi_tables, encode_dsdt, encode_fadt, encode_madt, encode_mcfg, encode_rsdp,
        encode_xsdt,
    };
    use crate::arch::x86_64::layout::{ACPI_TABLES_START, IOAPIC_START, LAPIC_START, RSDP_START};

    fn pci_windows() -> PciHostWindows {
        PciHostWindows {
            ecam: Ecam::new(0xe000_0000.into(), 3).unwrap(),
            mmio32: GpaRange::new(0xc000_0000.into(), 0xdfff_ffff.into()).unwrap(),
        }
    }

    fn wrapping_sum(bytes: &[u8]) -> u8 {
        bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b))
    }

    fn le_u16(bytes: &[u8], off: usize) -> u16 {
        u16::from_le_bytes(bytes[off..off + 2].try_into().unwrap())
    }

    fn le_u32(bytes: &[u8], off: usize) -> u32 {
        u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap())
    }

    fn le_u64(bytes: &[u8], off: usize) -> u64 {
        u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap())
    }

    #[test]
    fn all_encoded_tables_and_rsdp_have_valid_checksums() {
        let dsdt = encode_dsdt(&pci_windows());
        let mcfg = encode_mcfg(&pci_windows().ecam);
        let fadt = encode_fadt(0x9_fc00.into());
        let madt = encode_madt(NonZeroU8::new(4).unwrap());
        let xsdt = encode_xsdt(&[0x9_fc30.into(), 0x9_fd50.into()]);
        let rsdp = encode_rsdp(0x9_fe00.into());

        for table in [&dsdt, &fadt, &madt, &mcfg, &xsdt] {
            assert_eq!(wrapping_sum(table), 0);
        }
        assert_eq!(wrapping_sum(&rsdp[..RSDP_V1_LEN]), 0);
        assert_eq!(wrapping_sum(&rsdp), 0);
    }

    #[test]
    fn fadt_fields_match_acpi_6_5_offsets() {
        let dsdt = 0x9_fc00u64;
        let fadt = encode_fadt(dsdt.into());
        assert_eq!(fadt.len(), FADT_LEN);
        assert_eq!(&fadt[0..4], b"FACP");
        assert_eq!(le_u32(&fadt, 40), 0);
        assert_eq!(
            le_u16(&fadt, FADT_IAPC_BOOT_ARCH_OFF),
            FADT_IAPC_VGA_NOT_PRESENT | FADT_IAPC_CMOS_RTC_NOT_PRESENT
        );
        assert_eq!(
            le_u32(&fadt, FADT_FLAGS_OFF),
            FADT_F_HW_REDUCED_ACPI | FADT_F_PWR_BUTTON | FADT_F_SLP_BUTTON
        );
        assert_eq!(fadt[FADT_MINOR_VERSION_OFF], FADT_MINOR_VERSION);
        assert_eq!(le_u64(&fadt, FADT_X_DSDT_OFF), dsdt);
        assert_eq!(fadt[244..256], [1, 8, 0, 1, 0x00, 0x06, 0, 0, 0, 0, 0, 0]);
        assert_eq!(fadt[256..268], [1, 8, 0, 1, 0x01, 0x06, 0, 0, 0, 0, 0, 0]);
        assert_eq!(
            &fadt[FADT_HYPERVISOR_VENDOR_ID_OFF..FADT_HYPERVISOR_VENDOR_ID_OFF + 8],
            &HYPERVISOR_VENDOR_ID
        );
    }

    #[test]
    fn madt_encodes_ioapic_and_lapic_entries_for_vcpu_counts() {
        for n in [1u8, 4, MAX_XAPIC_VCPUS] {
            let madt = encode_madt(NonZeroU8::new(n).unwrap());
            assert_eq!(madt.len(), 44 + 12 + 8 * usize::from(n));
            assert_eq!(wrapping_sum(&madt), 0);
            assert_eq!(le_u32(&madt, 36), LAPIC_START.raw() as u32);
            assert_eq!(le_u32(&madt, 40), 0);

            assert_eq!(&madt[44..48], &[1, 12, 0, 0]);
            assert_eq!(le_u32(&madt, 48), IOAPIC_START.raw() as u32);
            assert_eq!(le_u32(&madt, 52), 0);

            let last = &madt[madt.len() - 8..];
            assert_eq!(&last[0..4], &[0, 8, n - 1, n - 1]);
            assert_eq!(le_u32(last, 4), 1);
        }
    }

    #[test]
    fn mcfg_covers_the_buses_of_the_ecam_window() {
        let mcfg = encode_mcfg(&pci_windows().ecam);
        assert_eq!(mcfg.len(), 60);
        assert_eq!(le_u64(&mcfg, 44), 0xe000_0000);
        assert_eq!(le_u16(&mcfg, 52), 0);
        assert_eq!(&mcfg[54..56], &[0, 3]);
    }

    #[test]
    fn build_acpi_tables_places_aligned_non_overlapping_tables_and_rejects_255() {
        let planned = build_acpi_tables(NonZeroU8::new(4).unwrap(), &pci_windows()).unwrap();
        assert_eq!(planned.rsdp, RSDP_START);
        let sigs: Vec<&[u8]> = planned.tables.iter().map(|(_, b)| &b[0..4]).collect();
        assert_eq!(sigs, vec![b"DSDT", b"FACP", b"APIC", b"MCFG", b"XSDT"]);

        let mut prev_end = ACPI_TABLES_START.raw();
        for (addr, bytes) in &planned.tables {
            assert_eq!(addr.raw() % 8, 0);
            assert!(addr.raw() >= prev_end);
            prev_end = addr.raw() + bytes.len() as u64;
            assert!(prev_end <= RSDP_START.raw());
            assert_eq!(wrapping_sum(bytes), 0);
        }

        let (dsdt_addr, _) = &planned.tables[0];
        let (fadt_addr, fadt) = &planned.tables[1];
        let (madt_addr, _) = &planned.tables[2];
        let (mcfg_addr, _) = &planned.tables[3];
        let (xsdt_addr, xsdt) = &planned.tables[4];

        assert_eq!(le_u64(fadt, FADT_X_DSDT_OFF), dsdt_addr.raw());
        assert_eq!(le_u64(xsdt, 36), fadt_addr.raw());
        assert_eq!(le_u64(xsdt, 44), madt_addr.raw());
        assert_eq!(le_u64(xsdt, 52), mcfg_addr.raw());
        assert_eq!(le_u64(&planned.rsdp_bytes, 24), xsdt_addr.raw());
        assert_eq!(wrapping_sum(&planned.rsdp_bytes[..RSDP_V1_LEN]), 0);
        assert_eq!(wrapping_sum(&planned.rsdp_bytes), 0);

        assert_eq!(
            build_acpi_tables(NonZeroU8::new(255).unwrap(), &pci_windows()).unwrap_err(),
            AcpiError::TooManyVcpus {
                requested: 255,
                max: MAX_XAPIC_VCPUS,
            }
        );
    }
}
