//! Scenario S1 (minimal): static layout with an unmapped hole and out-of-order file offsets.
//!
//! Verifies:
//! - a single 32-bit guest load straddling two adjacent memslots backed by non-adjacent,
//!   reversed `memfd` offsets returns the right bytes;
//! - a guest store lands at the expected `memfd` file offset;
//! - reads and writes into an unmapped GPA hole trap as `MmioRead` / `MmioWrite`.

use iced_x86::code_asm::{dword_ptr, eax};
use primitive::{Gpa, GpaRange, MemslotId, PioPort, VcpuId};

use crate::kvm::VcpuExit;
use crate::memlab::guest;
use crate::memlab::guest::{InitialSlot, Lab, PORT_DONE, PORT_REPORT};

#[test]
fn s1_straddling_slot_load_and_hole_mmio() {
    const MIB: usize = 0x10_0000;
    let entry: Gpa = 0x1000.into();

    // VA = base + GPA across an 8 MiB reservation backed by an 8 MiB sealed memfd.
    // Slot 1 and slot 2 are adjacent in GPA (0x20_0000..0x40_0000) but backed by reversed,
    // non-adjacent offsets in the memfd (0x50_0000 and 0x20_0000).
    let (lab, ptrs) = Lab::new(
        "memlab-s1",
        (8 * MIB) as u64,
        8 * MIB,
        &[
            InitialSlot {
                slot: MemslotId::new(0),
                gpa: GpaRange::from_start_len(0.into(), MIB as u64).unwrap(),
                res_offset: 0,
                file_offset: 0,
            },
            InitialSlot {
                slot: MemslotId::new(1),
                gpa: GpaRange::from_start_len(0x20_0000.into(), MIB as u64).unwrap(),
                res_offset: 0x20_0000,
                file_offset: 0x50_0000,
            },
            InitialSlot {
                slot: MemslotId::new(2),
                gpa: GpaRange::from_start_len(0x30_0000.into(), MIB as u64).unwrap(),
                res_offset: 0x30_0000,
                file_offset: 0x20_0000,
            },
        ],
        |_| {},
    );

    // Pre-fill the boundary bytes straddling slot 1 (0x2f_fffc..0x30_0000) and slot 2
    // (0x30_0000..0x30_0004).
    // SAFETY: `ptrs[1]` and `ptrs[2]` are valid 1 MiB writable mappings and no vCPU runs yet.
    unsafe {
        guest::write_bytes(ptrs[1], 0x0f_fffc, &[0x11, 0x22, 0x33, 0x44]);
        guest::write_bytes(ptrs[2], 0x0, &[0x55, 0x66, 0x77, 0x88]);
    }

    let code = guest::assemble32(entry.raw(), |a| {
        // Unaligned 32-bit load straddling slot 1 / slot 2 boundary -> 0x6655_4433.
        a.mov(eax, dword_ptr(0x2f_fffe_u32))?;
        guest::emit_out_eax(a, PORT_REPORT)?;

        // Store into slot 2 -> memfd offset 0x20_0004.
        a.mov(dword_ptr(0x30_0004_u32), 0xcafe_f00d_u32)?;

        // Load from unmapped hole at 0x18_0000 -> MmioRead (host fills 0x5a5a_5a5a).
        a.mov(eax, dword_ptr(0x18_0000_u32))?;
        guest::emit_out_eax(a, PORT_REPORT)?;

        // Store into unmapped hole at 0x18_0010 -> MmioWrite.
        a.mov(dword_ptr(0x18_0010_u32), 0x1234_5678_u32)?;

        guest::emit_out_eax(a, PORT_DONE)?;
        a.hlt()
    });
    // SAFETY: `ptrs[0]` maps `[0, 0x10_0000)` and no vCPU is running yet.
    unsafe { guest::write_bytes(ptrs[0], 0x1000, &code) };

    let mut vcpu = lab.create_vcpu(VcpuId::new(0), entry);

    let mut reports = Vec::new();
    let mut mmio_reads = Vec::new();
    let mut mmio_writes = Vec::new();

    loop {
        match vcpu.run().unwrap() {
            VcpuExit::IoOut { port, data } if port == PioPort::new(PORT_REPORT) => {
                let bytes: [u8; 4] = data.try_into().expect("4-byte report");
                reports.push(u32::from_le_bytes(bytes));
            }
            VcpuExit::IoOut { port, .. } if port == PioPort::new(PORT_DONE) => break,
            VcpuExit::MmioRead { addr, data } => {
                mmio_reads.push((addr, data.len()));
                data.copy_from_slice(&0x5a5a_5a5a_u32.to_le_bytes());
            }
            VcpuExit::MmioWrite { addr, data } => {
                mmio_writes.push((addr, data.to_vec()));
            }
            other => panic!("unexpected vCPU exit in S1: {other:?}"),
        }
    }

    assert_eq!(reports, vec![0x6655_4433, 0x5a5a_5a5a]);
    assert_eq!(mmio_reads, vec![(0x18_0000.into(), 4)]);
    assert_eq!(
        mmio_writes,
        vec![(0x18_0010.into(), 0x1234_5678_u32.to_le_bytes().to_vec())]
    );
    assert_eq!(lab.memfd().pread_u32(0x20_0004), 0xcafe_f00d);
}
