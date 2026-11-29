//! Byte-oriented ACPI for the baseline x86 platform. No host state or I/O.

use anyhow::{Result, ensure};

use crate::memory::{AddressMap, WindowKind, x86_64};

pub const RSDP_ADDR: u64 = 0x2_0000;
pub const RSDT_ADDR: u64 = 0x2_0040;
pub const XSDT_ADDR: u64 = 0x2_0080;
pub const FADT_ADDR: u64 = 0x2_0100;
pub const MADT_ADDR: u64 = 0x2_0400;
pub const MCFG_ADDR: u64 = 0x2_1400;
pub const DSDT_ADDR: u64 = 0x2_2000;
/// ID 254 belongs to the IOAPIC; ID 255 is the xAPIC broadcast destination.
pub const MAX_VCPUS: u32 = 254;
pub const IOAPIC_ID: u8 = 254;
pub const PM1_EVENT_PORT: u16 = 0x600;
pub const PM1_CONTROL_PORT: u16 = 0x604;
pub const PM_TIMER_PORT: u16 = 0x608;
pub const RESET_PORT: u16 = 0xcf9;
pub const SCI_IRQ: u16 = 9;

pub(crate) struct AcpiTables {
    pub(crate) bytes: Vec<u8>,
}

impl AcpiTables {
    pub(crate) fn build(vcpus: u32, map: &AddressMap) -> Result<Self> {
        let window = |kind| {
            map.windows()
                .iter()
                .find(|window| window.kind == kind)
                .map(|window| (window.range.start().0, window.range.end().0))
        };
        ensure!(
            window(WindowKind::PciEcam)
                == Some((x86_64::ECAM_START, x86_64::ECAM_START + x86_64::ECAM_SIZE)),
            "ACPI requires the baseline ECAM window"
        );
        ensure!(
            window(WindowKind::PciMmio32) == Some((x86_64::MMIO32_START, x86_64::ECAM_START)),
            "ACPI requires the baseline 32-bit PCI window"
        );
        Self::encode(vcpus, window(WindowKind::PciMmio64))
    }

    fn encode(vcpus: u32, mmio64: Option<(u64, u64)>) -> Result<Self> {
        ensure!(
            (1..=MAX_VCPUS).contains(&vcpus),
            "unsupported vCPU count {vcpus}"
        );
        if let Some((start, end)) = mmio64 {
            ensure!(start >= 1 << 32 && start < end, "invalid 64-bit PCI window");
        }
        let dsdt = table(b"DSDT", 2, &dsdt(mmio64));
        let end = DSDT_ADDR + dsdt.len() as u64;
        ensure!(end <= x86_64::LEGACY_HOLE_START, "ACPI exceeds low RAM");
        let mut bytes = vec![0; (end - RSDP_ADDR) as usize];
        let mut install = |address: u64, data: &[u8]| {
            let offset = (address - RSDP_ADDR) as usize;
            bytes[offset..offset + data.len()].copy_from_slice(data);
        };
        let pointers = [FADT_ADDR, MADT_ADDR, MCFG_ADDR];
        let rsdt: Vec<_> = pointers
            .iter()
            .flat_map(|p| (*p as u32).to_le_bytes())
            .collect();
        let xsdt: Vec<_> = pointers.iter().flat_map(|p| p.to_le_bytes()).collect();
        install(RSDT_ADDR, &table(b"RSDT", 1, &rsdt));
        install(XSDT_ADDR, &table(b"XSDT", 1, &xsdt));
        install(FADT_ADDR, &fadt());
        install(MADT_ADDR, &madt(vcpus));
        install(MCFG_ADDR, &mcfg());
        install(DSDT_ADDR, &dsdt);
        let mut rsdp = vec![0; 36];
        rsdp[..8].copy_from_slice(b"RSD PTR ");
        rsdp[9..15].copy_from_slice(b"DBEVOL");
        rsdp[15] = 2;
        put32(&mut rsdp, 16, RSDT_ADDR as u32);
        put32(&mut rsdp, 20, 36);
        put64(&mut rsdp, 24, XSDT_ADDR);
        rsdp[8] = checksum(&rsdp[..20]);
        rsdp[32] = checksum(&rsdp);
        install(RSDP_ADDR, &rsdp);
        Ok(Self { bytes })
    }
}

fn checksum(bytes: &[u8]) -> u8 {
    0u8.wrapping_sub(bytes.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte)))
}

fn put16(bytes: &mut [u8], offset: usize, value: u16) {
    bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn put32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn put64(bytes: &mut [u8], offset: usize, value: u64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn table(signature: &[u8; 4], revision: u8, body: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0; 36];
    bytes[..4].copy_from_slice(signature);
    put32(&mut bytes, 4, (36 + body.len()) as u32);
    bytes[8] = revision;
    bytes[10..16].copy_from_slice(b"DBEVOL");
    bytes[16..24].copy_from_slice(b"DBEVOLVM");
    put32(&mut bytes, 24, 1);
    bytes[28..32].copy_from_slice(b"DBEV");
    put32(&mut bytes, 32, 1);
    bytes.extend_from_slice(body);
    bytes[9] = checksum(&bytes);
    bytes
}

fn gas(bytes: &mut [u8], offset: usize, width: u8, access: u8, address: u64) {
    bytes[offset] = 1; // System IO.
    bytes[offset + 1] = width;
    bytes[offset + 3] = access;
    put64(bytes, offset + 4, address);
}

fn fadt() -> Vec<u8> {
    // ACPI 6.5 FADT. FACS and suspend states are absent; only S5 is advertised.
    let mut bytes = table(b"FACP", 6, &vec![0; 240]);
    bytes[9] = 0;
    put32(&mut bytes, 40, DSDT_ADDR as u32);
    put16(&mut bytes, 46, SCI_IRQ);
    put32(&mut bytes, 56, PM1_EVENT_PORT as u32);
    put32(&mut bytes, 64, PM1_CONTROL_PORT as u32);
    put32(&mut bytes, 76, PM_TIMER_PORT as u32);
    bytes[88] = 4;
    bytes[89] = 2;
    bytes[91] = 4;
    put16(&mut bytes, 96, 0xffff); // No C2/C3 support.
    put16(&mut bytes, 98, 0xffff);
    put16(&mut bytes, 109, 1); // Legacy devices present; no i8042.
    // Control-method power/sleep buttons, 32-bit timer, reset register supported.
    put32(&mut bytes, 112, (1 << 4) | (1 << 5) | (1 << 8) | (1 << 10));
    gas(&mut bytes, 116, 8, 1, RESET_PORT as u64);
    bytes[128] = 6; // Full reset through the chipset reset port.
    bytes[131] = 5; // ACPI minor revision.
    put64(&mut bytes, 140, DSDT_ADDR);
    gas(&mut bytes, 148, 32, 2, PM1_EVENT_PORT as u64);
    gas(&mut bytes, 172, 16, 2, PM1_CONTROL_PORT as u64);
    gas(&mut bytes, 208, 32, 3, PM_TIMER_PORT as u64);
    bytes[9] = checksum(&bytes);
    bytes
}

fn madt(vcpus: u32) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&(x86_64::LAPIC_START as u32).to_le_bytes());
    body.extend_from_slice(&1u32.to_le_bytes()); // PCAT_COMPAT: dual 8259 PICs.
    for id in 0..vcpus {
        body.extend_from_slice(&[0, 8, id as u8, id as u8]);
        body.extend_from_slice(&1u32.to_le_bytes()); // Enabled.
    }
    body.extend_from_slice(&[1, 12, IOAPIC_ID, 0]);
    body.extend_from_slice(&(x86_64::IOAPIC_START as u32).to_le_bytes());
    body.extend_from_slice(&0u32.to_le_bytes()); // First GSI.
    for (irq, gsi, flags) in [(0u8, 0u32, 0u16), (SCI_IRQ as u8, SCI_IRQ as u32, 0xd)] {
        body.extend_from_slice(&[2, 10, 0, irq]);
        body.extend_from_slice(&gsi.to_le_bytes());
        body.extend_from_slice(&flags.to_le_bytes());
    }
    body.extend_from_slice(&[4, 6, 0xff, 0, 0, 1]); // All CPUs, LINT1 NMI.
    table(b"APIC", 5, &body)
}

fn mcfg() -> Vec<u8> {
    let mut body = vec![0; 24];
    put64(&mut body, 8, x86_64::ECAM_START);
    body[19] = 255; // Segment 0, buses 0 through 255.
    table(b"MCFG", 1, &body)
}

// This small AML encoder implements only the data objects needed by this board.
// PkgLength includes its own encoding, but never the preceding opcode.
fn package(opcode: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut bytes = opcode.to_vec();
    let count = (1..=4)
        .find(|count| {
            payload.len() + count < (1usize << if *count == 1 { 6 } else { 4 + 8 * (count - 1) })
        })
        .expect("baseline AML package fits in 28 bits");
    let size = payload.len() + count;
    if count == 1 {
        bytes.push(size as u8);
    } else {
        bytes.push((((count - 1) as u8) << 6) | (size as u8 & 0xf));
        for index in 0..count - 1 {
            bytes.push((size >> (4 + 8 * index)) as u8);
        }
    }
    bytes.extend_from_slice(payload);
    bytes
}

fn integer(value: u64) -> Vec<u8> {
    match value {
        0 => vec![0],
        1 => vec![1],
        2..=0xff => vec![0x0a, value as u8],
        0x100..=0xffff => [vec![0x0b], (value as u16).to_le_bytes().to_vec()].concat(),
        0x1_0000..=0xffff_ffff => [vec![0x0c], (value as u32).to_le_bytes().to_vec()].concat(),
        _ => [vec![0x0e], value.to_le_bytes().to_vec()].concat(),
    }
}

fn string(value: &[u8]) -> Vec<u8> {
    [vec![0x0d], value.to_vec(), vec![0]].concat()
}

fn named(name: &[u8; 4], value: &[u8]) -> Vec<u8> {
    [vec![8], name.to_vec(), value.to_vec()].concat()
}

fn resource_buffer(mut resources: Vec<u8>) -> Vec<u8> {
    resources.extend_from_slice(&[0x79, 0]); // EndTag, checksum not supplied.
    package(
        &[0x11],
        &[integer(resources.len() as u64), resources].concat(),
    )
}

fn address_resource(tag: u8, kind: u8, flags: u8, width: usize, min: u64, max: u64) -> Vec<u8> {
    let mut bytes = vec![tag];
    bytes.extend_from_slice(&((3 + 5 * width) as u16).to_le_bytes());
    bytes.extend_from_slice(&[kind, 0x0c, flags]); // Producer; fixed min/max.
    for value in [0, min, max, 0, max - min + 1] {
        bytes.extend_from_slice(&value.to_le_bytes()[..width]);
    }
    bytes
}

fn dsdt(mmio64: Option<(u64, u64)>) -> Vec<u8> {
    let mut resources = address_resource(0x88, 2, 0, 2, 0, 255); // Bus numbers.
    resources.extend(address_resource(0x88, 1, 3, 2, 0x1000, 0xffff));
    resources.extend(address_resource(
        0x87,
        0,
        1,
        4,
        x86_64::MMIO32_START,
        x86_64::ECAM_START - 1,
    ));
    if let Some((start, end)) = mmio64 {
        resources.extend(address_resource(0x8a, 0, 1, 8, start, end - 1));
    }
    let mut pci = b"PCI0".to_vec();
    pci.extend(named(b"_HID", &string(b"PNP0A08")));
    pci.extend(named(b"_CID", &string(b"PNP0A03")));
    pci.extend(named(b"_SEG", &integer(0)));
    pci.extend(named(b"_BBN", &integer(0)));
    pci.extend(named(b"_UID", &integer(0)));
    pci.extend(named(b"_ADR", &integer(0)));
    pci.extend(named(b"_CBA", &integer(x86_64::ECAM_START)));
    pci.extend(named(b"_CRS", &resource_buffer(resources)));
    let mut routes = vec![31];
    for device in 1..=31 {
        let route = [
            vec![4],
            integer((device << 16) | 0xffff),
            integer(0), // INTA.
            integer(0), // No link device: the next field is the GSI.
            integer(16 + (device - 1) % 4),
        ]
        .concat();
        routes.extend(package(&[0x12], &route));
    }
    pci.extend(named(b"_PRT", &package(&[0x12], &routes)));
    let mut board = b"RES0".to_vec();
    board.extend(named(b"_HID", &string(b"PNP0C02")));
    // ECAM belongs to the motherboard, not the allocatable PCI BAR aperture.
    let mut reserved = vec![0x86, 9, 0, 1]; // Memory32Fixed, read/write.
    reserved.extend_from_slice(&(x86_64::ECAM_START as u32).to_le_bytes());
    reserved.extend_from_slice(&(x86_64::ECAM_SIZE as u32).to_le_bytes());
    reserved.extend_from_slice(&[0x4b, 0x00, 0x06, 12, 0x4b, 0xf9, 0x0c, 1]);
    board.extend(named(b"_CRS", &resource_buffer(reserved)));
    let scope = [
        b"\\_SB_".to_vec(),
        package(&[0x5b, 0x82], &pci),
        package(&[0x5b, 0x82], &board),
    ]
    .concat();
    let mut aml = package(&[0x10], &scope);
    aml.extend(named(b"_S5_", &package(&[0x12], &[2, 0x0a, 5, 0x0a, 5])));
    aml
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn u32_at(bytes: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
    }

    fn u64_at(bytes: &[u8], at: usize) -> u64 {
        u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
    }

    fn at(tables: &AcpiTables, address: u64) -> &[u8] {
        let start = (address - RSDP_ADDR) as usize;
        let length = u32_at(&tables.bytes, start + 4) as usize;
        &tables.bytes[start..start + length]
    }

    #[test]
    fn every_table_has_a_valid_header_length_and_checksum() {
        for count in [1, 2, MAX_VCPUS] {
            let tables = AcpiTables::encode(count, Some((1 << 32, 1 << 40))).unwrap();
            for (address, signature, length) in [
                (RSDT_ADDR, b"RSDT", 48),
                (XSDT_ADDR, b"XSDT", 60),
                (FADT_ADDR, b"FACP", 276),
                (MADT_ADDR, b"APIC", 82 + 8 * count as usize),
                (MCFG_ADDR, b"MCFG", 60),
                (
                    DSDT_ADDR,
                    b"DSDT",
                    36 + dsdt(Some((1 << 32, 1 << 40))).len(),
                ),
            ] {
                let bytes = at(&tables, address);
                assert_eq!(&bytes[..4], signature);
                assert_eq!(bytes.len(), length);
                assert_eq!(checksum(bytes), 0);
                assert_eq!(&bytes[10..16], b"DBEVOL");
            }
            assert_eq!(checksum(&tables.bytes[..20]), 0);
            assert_eq!(checksum(&tables.bytes[..36]), 0);
            assert_eq!(&tables.bytes[..8], b"RSD PTR ");
            assert_eq!(u32_at(&tables.bytes, 20), 36);
            assert_eq!(u32_at(&tables.bytes, 16), RSDT_ADDR as u32);
            assert_eq!(u64_at(&tables.bytes, 24), XSDT_ADDR);
            for (index, pointer) in [FADT_ADDR, MADT_ADDR, MCFG_ADDR].iter().enumerate() {
                assert_eq!(
                    u32_at(at(&tables, RSDT_ADDR), 36 + 4 * index),
                    *pointer as u32
                );
                assert_eq!(u64_at(at(&tables, XSDT_ADDR), 36 + 8 * index), *pointer);
            }
            assert!(RSDP_ADDR + tables.bytes.len() as u64 <= x86_64::LEGACY_HOLE_START);
        }
    }

    #[test]
    fn fadt_ports_lengths_flags_and_dsdt_pointers_agree() {
        let bytes = fadt();
        assert_eq!(bytes.len(), 276);
        assert_eq!(bytes[8], 6);
        assert_eq!(bytes[131], 5);
        assert_eq!(u32_at(&bytes, 40), DSDT_ADDR as u32);
        assert_eq!(u64_at(&bytes, 140), DSDT_ADDR);
        assert_eq!(u32_at(&bytes, 36), 0); // No FACS.
        assert_eq!(u64_at(&bytes, 132), 0);
        assert_eq!(&bytes[46..48], &SCI_IRQ.to_le_bytes());
        assert_eq!(u32_at(&bytes, 48), 0); // Always in ACPI mode, no SMI command.
        for (legacy, gas_at, port, width, access, len_at) in [
            (56, 148, PM1_EVENT_PORT, 32, 2, 88),
            (64, 172, PM1_CONTROL_PORT, 16, 2, 89),
            (76, 208, PM_TIMER_PORT, 32, 3, 91),
        ] {
            assert_eq!(u32_at(&bytes, legacy), port as u32);
            assert_eq!(&bytes[gas_at..gas_at + 4], &[1, width, 0, access]);
            assert_eq!(u64_at(&bytes, gas_at + 4), port as u64);
            assert_eq!(bytes[len_at], width / 8);
        }
        assert_eq!(&bytes[116..120], &[1, 8, 0, 1]);
        assert_eq!(u64_at(&bytes, 120), RESET_PORT as u64);
        assert_eq!(bytes[128], 6);
        assert_eq!(u32_at(&bytes, 112), 0x530);
        assert_eq!(checksum(&bytes), 0);
    }

    #[test]
    fn madt_ids_interrupt_overrides_and_mcfg_are_consistent() {
        let bytes = madt(MAX_VCPUS);
        assert_eq!(u32_at(&bytes, 36), x86_64::LAPIC_START as u32);
        assert_eq!(u32_at(&bytes, 40), 1);
        let mut offset = 44;
        for id in 0..MAX_VCPUS {
            assert_eq!(&bytes[offset..offset + 4], &[0, 8, id as u8, id as u8]);
            assert_eq!(u32_at(&bytes, offset + 4), 1);
            offset += 8;
        }
        assert_eq!(&bytes[offset..offset + 4], &[1, 12, IOAPIC_ID, 0]);
        assert_eq!(u32_at(&bytes, offset + 4), x86_64::IOAPIC_START as u32);
        assert_eq!(u32_at(&bytes, offset + 8), 0);
        offset += 12;
        assert_eq!(
            &bytes[offset..offset + 10],
            &[2, 10, 0, 0, 0, 0, 0, 0, 0, 0]
        );
        offset += 10;
        assert_eq!(
            &bytes[offset..offset + 10],
            &[2, 10, 0, 9, 9, 0, 0, 0, 13, 0]
        );
        offset += 10;
        assert_eq!(&bytes[offset..], &[4, 6, 255, 0, 0, 1]);
        let bytes = mcfg();
        assert_eq!(u64_at(&bytes, 44), x86_64::ECAM_START);
        assert_eq!(&bytes[52..], &[0, 0, 0, 255, 0, 0, 0, 0]);
    }

    // An independent decoder checks package boundaries and object values, not
    // just the occurrence of name strings in the emitted AML.
    #[derive(Debug, PartialEq)]
    enum Value {
        Integer(u64),
        String(String),
        Buffer(Vec<u8>),
        Package(Vec<Value>),
    }

    fn decode_package<'a>(input: &mut &'a [u8]) -> &'a [u8] {
        let count = (input[0] >> 6) as usize + 1;
        let mut len = if count == 1 {
            input[0] as usize
        } else {
            (input[0] & 15) as usize
        };
        for index in 1..count {
            len |= (input[index] as usize) << (4 + 8 * (index - 1));
        }
        assert!(len >= count && len <= input.len());
        let body = &input[count..len];
        *input = &input[len..];
        body
    }

    fn value(input: &mut &[u8]) -> Value {
        let opcode = input[0];
        *input = &input[1..];
        match opcode {
            0 | 1 => Value::Integer(opcode as u64),
            0x0a | 0x0b | 0x0c | 0x0e => {
                let size = match opcode {
                    0x0a => 1,
                    0x0b => 2,
                    0x0c => 4,
                    _ => 8,
                };
                let mut bytes = [0; 8];
                bytes[..size].copy_from_slice(&input[..size]);
                *input = &input[size..];
                Value::Integer(u64::from_le_bytes(bytes))
            }
            0x0d => {
                let len = input.iter().position(|b| *b == 0).unwrap();
                let result = String::from_utf8(input[..len].to_vec()).unwrap();
                *input = &input[len + 1..];
                Value::String(result)
            }
            0x11 => {
                let mut body = decode_package(input);
                let Value::Integer(size) = value(&mut body) else {
                    panic!("buffer length")
                };
                assert_eq!(size as usize, body.len());
                Value::Buffer(body.to_vec())
            }
            0x12 => {
                let mut body = decode_package(input);
                let count = body[0];
                body = &body[1..];
                let values = (0..count).map(|_| value(&mut body)).collect();
                assert!(body.is_empty());
                Value::Package(values)
            }
            _ => panic!("unexpected AML opcode {opcode:x}"),
        }
    }

    fn names(mut input: &[u8], prefix: &str, objects: &mut BTreeMap<String, Value>) {
        while !input.is_empty() {
            match input[0] {
                8 => {
                    let name = std::str::from_utf8(&input[1..5]).unwrap();
                    input = &input[5..];
                    assert!(
                        objects
                            .insert(format!("{prefix}.{name}"), value(&mut input))
                            .is_none()
                    );
                }
                0x10 | 0x5b => {
                    let scope = input[0] == 0x10;
                    if !scope {
                        assert_eq!(input[1], 0x82);
                    }
                    input = &input[if scope { 1 } else { 2 }..];
                    let body = decode_package(&mut input);
                    let n = if scope { 5 } else { 4 };
                    let name = std::str::from_utf8(&body[..n]).unwrap();
                    names(&body[n..], &format!("{prefix}.{name}"), objects);
                }
                _ => panic!("unexpected term"),
            }
        }
    }

    #[test]
    fn aml_root_resources_routing_and_s5_decode_exactly() {
        for mmio64 in [None, Some((1 << 32, 1 << 40))] {
            let mut objects = BTreeMap::new();
            names(&dsdt(mmio64), "", &mut objects);
            let pci = ".\\_SB_.PCI0";
            assert_eq!(
                objects[&format!("{pci}._HID")],
                Value::String("PNP0A08".into())
            );
            assert_eq!(
                objects[&format!("{pci}._CID")],
                Value::String("PNP0A03".into())
            );
            for name in ["_SEG", "_BBN", "_UID", "_ADR"] {
                assert_eq!(objects[&format!("{pci}.{name}")], Value::Integer(0));
            }
            assert_eq!(
                objects[&format!("{pci}._CBA")],
                Value::Integer(x86_64::ECAM_START)
            );
            let Value::Package(routes) = &objects[&format!("{pci}._PRT")] else {
                panic!("routes")
            };
            assert_eq!(routes.len(), 31);
            for (index, route) in routes.iter().enumerate() {
                let device = index as u64 + 1;
                assert_eq!(
                    *route,
                    Value::Package(vec![
                        Value::Integer(device << 16 | 0xffff),
                        Value::Integer(0),
                        Value::Integer(0),
                        Value::Integer(16 + (device - 1) % 4),
                    ])
                );
            }
            assert_eq!(
                objects["._S5_"],
                Value::Package(vec![Value::Integer(5), Value::Integer(5)])
            );
            let Value::Buffer(resources) = &objects[&format!("{pci}._CRS")] else {
                panic!("resources")
            };
            let mut offset = 0;
            for (tag, width, kind, min, max) in [
                (0x88, 2, 2, 0u64, 255u64),
                (0x88, 2, 1, 0x1000, 0xffff),
                (0x87, 4, 0, x86_64::MMIO32_START, x86_64::ECAM_START - 1),
            ]
            .into_iter()
            .chain(mmio64.map(|(start, end)| (0x8a, 8, 0, start, end - 1)))
            {
                assert_eq!(resources[offset], tag);
                assert_eq!(
                    u16::from_le_bytes(resources[offset + 1..offset + 3].try_into().unwrap())
                        as usize,
                    3 + 5 * width
                );
                assert_eq!(resources[offset + 3], kind);
                assert_eq!(resources[offset + 4], 0x0c);
                let read = |index| {
                    let mut bytes = [0; 8];
                    bytes[..width].copy_from_slice(
                        &resources[offset + 6 + index * width..offset + 6 + (index + 1) * width],
                    );
                    u64::from_le_bytes(bytes)
                };
                assert_eq!(
                    [read(0), read(1), read(2), read(3), read(4)],
                    [0, min, max, 0, max - min + 1]
                );
                offset += 6 + 5 * width;
            }
            assert_eq!(&resources[offset..], &[0x79, 0]);
            let Value::Buffer(reserved) = &objects[".\\_SB_.RES0._CRS"] else {
                panic!("reserved")
            };
            assert_eq!(&reserved[..4], &[0x86, 9, 0, 1]);
            assert_eq!(u32_at(reserved, 4), x86_64::ECAM_START as u32);
            assert_eq!(u32_at(reserved, 8), x86_64::ECAM_SIZE as u32);
            assert_eq!(
                &reserved[12..],
                &[0x4b, 0, 6, 12, 0x4b, 0xf9, 0x0c, 1, 0x79, 0]
            );
        }
    }

    #[test]
    fn aml_package_lengths_cover_encoding_boundaries() {
        for len in [0, 1, 62, 63, 64, 4093, 4094, 4095, 1 << 20] {
            let payload = vec![0x5a; len];
            let encoded = package(&[0x11], &payload);
            let mut input = &encoded[1..];
            assert_eq!(decode_package(&mut input), payload);
            assert!(input.is_empty());
        }
    }

    #[test]
    fn rejects_invalid_cpu_counts_and_apertures() {
        for count in [0, MAX_VCPUS + 1, u32::MAX] {
            assert!(AcpiTables::encode(count, None).is_err());
        }
        for window in [(0, 1 << 32), (1 << 32, 1 << 32), (1 << 40, 1 << 32)] {
            assert!(AcpiTables::encode(1, Some(window)).is_err());
        }
    }
}
