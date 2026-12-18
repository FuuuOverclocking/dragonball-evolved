//! Single-threaded PIO command interpreter for driving deterministic guest memory accesses.
//!
//! Each command returns while the vCPU is paused in userspace waiting for the next `PORT_GATE`
//! opcode, so the host can safely mutate memslots or punch holes between commands without
//! concurrency.

use iced_x86::code_asm::{dword_ptr, dx, eax, ebx, ecx, edi, edx, esi};
use primitive::{Gpa, PioPort};

use crate::kvm::{KvmVcpu, VcpuExit};
use crate::memlab::guest;
use crate::memlab::guest::{PORT_ARG, PORT_DONE, PORT_GATE, PORT_REPORT};

const OP_READ: u32 = 1;
const OP_WRITE: u32 = 2;
const OP_SWEEP: u32 = 3;
const MMIO_SENTINEL: u32 = 0x5e5e_5e5e;

/// Assembles the 32-bit guest interpreter loop starting at `entry`.
pub(super) fn program(entry: Gpa) -> Vec<u8> {
    guest::assemble32(entry.raw(), |a| {
        let mut top = a.create_label();
        let mut op_read = a.create_label();
        let mut op_write = a.create_label();
        let mut op_sweep = a.create_label();
        let mut sweep_loop = a.create_label();

        a.set_label(&mut top)?;
        a.mov(edx, u32::from(PORT_GATE))?;
        a.in_(eax, dx)?;
        a.cmp(eax, OP_READ)?;
        a.je(op_read)?;
        a.cmp(eax, OP_WRITE)?;
        a.je(op_write)?;
        a.cmp(eax, OP_SWEEP)?;
        a.je(op_sweep)?;
        a.mov(edx, u32::from(PORT_DONE))?;
        a.out(dx, eax)?;
        a.jmp(top)?;

        a.set_label(&mut op_read)?;
        a.mov(edx, u32::from(PORT_ARG))?;
        a.in_(eax, dx)?;
        a.mov(eax, dword_ptr(eax))?;
        a.mov(edx, u32::from(PORT_REPORT))?;
        a.out(dx, eax)?;
        a.jmp(top)?;

        a.set_label(&mut op_write)?;
        a.mov(edx, u32::from(PORT_ARG))?;
        a.in_(eax, dx)?;
        a.mov(ebx, eax)?;
        a.in_(eax, dx)?;
        a.mov(dword_ptr(ebx), eax)?;
        a.mov(edx, u32::from(PORT_REPORT))?;
        a.out(dx, eax)?;
        a.jmp(top)?;

        a.set_label(&mut op_sweep)?;
        a.mov(edx, u32::from(PORT_ARG))?;
        a.in_(eax, dx)?;
        a.mov(edi, eax)?;
        a.in_(eax, dx)?;
        a.mov(esi, eax)?;
        a.in_(eax, dx)?;
        a.mov(ecx, eax)?;
        a.in_(eax, dx)?;
        a.set_label(&mut sweep_loop)?;
        a.mov(dword_ptr(edi), eax)?;
        a.add(edi, ecx)?;
        a.cmp(edi, esi)?;
        a.jb(sweep_loop)?;
        a.mov(edx, u32::from(PORT_REPORT))?;
        a.out(dx, eax)?;
        a.jmp(top)
    })
}

/// Host driver for a vCPU running [`program`].
pub(super) struct Interp {
    vcpu: KvmVcpu,
    mmio_exits: usize,
}

impl Interp {
    pub(super) fn new(vcpu: KvmVcpu) -> Self {
        Self {
            vcpu,
            mmio_exits: 0,
        }
    }

    pub(super) fn read(&mut self, gpa: Gpa) -> u32 {
        let addr = u32::try_from(gpa.raw()).expect("32-bit guest GPA");
        self.supply_in(PORT_GATE, OP_READ);
        self.supply_in(PORT_ARG, addr);
        self.take_report()
    }

    pub(super) fn write(&mut self, gpa: Gpa, value: u32) {
        let addr = u32::try_from(gpa.raw()).expect("32-bit guest GPA");
        self.supply_in(PORT_GATE, OP_WRITE);
        self.supply_in(PORT_ARG, addr);
        self.supply_in(PORT_ARG, value);
        assert_eq!(self.take_report(), value);
    }

    pub(super) fn sweep(&mut self, start: Gpa, end: Gpa, stride: u32, value: u32) {
        let start_u32 = u32::try_from(start.raw()).expect("32-bit guest GPA");
        let end_u32 = u32::try_from(end.raw()).expect("32-bit guest GPA");
        assert!(start_u32 < end_u32);
        assert!(stride > 0);
        assert!(
            end_u32.checked_add(stride).is_some(),
            "sweep end + stride would overflow u32"
        );
        self.supply_in(PORT_GATE, OP_SWEEP);
        self.supply_in(PORT_ARG, start_u32);
        self.supply_in(PORT_ARG, end_u32);
        self.supply_in(PORT_ARG, stride);
        self.supply_in(PORT_ARG, value);
        assert_eq!(self.take_report(), value);
    }

    pub(super) fn mmio_exits(&self) -> usize {
        self.mmio_exits
    }

    fn supply_in(&mut self, expected_port: u16, value: u32) {
        loop {
            match self.vcpu.run().unwrap() {
                VcpuExit::IoIn { port, data }
                    if port == PioPort::new(expected_port) && data.len() == 4 =>
                {
                    data.copy_from_slice(&value.to_le_bytes());
                    return;
                }
                VcpuExit::MmioRead { data, .. } => {
                    if data.len() == 4 {
                        data.copy_from_slice(&MMIO_SENTINEL.to_le_bytes());
                    } else {
                        data.fill(0x5e);
                    }
                    self.mmio_exits += 1;
                }
                VcpuExit::MmioWrite { .. } => {
                    self.mmio_exits += 1;
                }
                other => panic!(
                    "unexpected vCPU exit while supplying IoIn({expected_port:#x}): {other:?}"
                ),
            }
        }
    }

    fn take_report(&mut self) -> u32 {
        loop {
            match self.vcpu.run().unwrap() {
                VcpuExit::IoOut { port, data }
                    if port == PioPort::new(PORT_REPORT) && data.len() == 4 =>
                {
                    return u32::from_le_bytes(data.try_into().unwrap());
                }
                VcpuExit::MmioRead { data, .. } => {
                    if data.len() == 4 {
                        data.copy_from_slice(&MMIO_SENTINEL.to_le_bytes());
                    } else {
                        data.fill(0x5e);
                    }
                    self.mmio_exits += 1;
                }
                VcpuExit::MmioWrite { .. } => {
                    self.mmio_exits += 1;
                }
                other => panic!("unexpected vCPU exit while waiting for PORT_REPORT: {other:?}"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use primitive::{GpaRange, MemslotId, VcpuId};

    use super::{Interp, program};
    use crate::memlab::guest;
    use crate::memlab::guest::{InitialSlot, Lab};

    #[test]
    fn interp_read_write_roundtrip() {
        const MIB: usize = 0x10_0000;
        let entry = 0x1000.into();
        let (lab, ptrs) = Lab::new(
            "memlab-interp",
            (4 * MIB) as u64,
            4 * MIB,
            &[
                InitialSlot {
                    slot: MemslotId::new(0),
                    gpa: GpaRange::from_start_len(0.into(), MIB as u64).unwrap(),
                    res_offset: 0,
                    file_offset: 0,
                },
                InitialSlot {
                    slot: MemslotId::new(1),
                    gpa: GpaRange::from_start_len(0x20_0000.into(), (2 * MIB) as u64).unwrap(),
                    res_offset: 0x20_0000,
                    file_offset: 0x20_0000,
                },
            ],
            |_| {},
        );

        let code = program(entry);
        // SAFETY: `ptrs[0]` maps `[0, 0x10_0000)` and no vCPU is running yet.
        unsafe { guest::write_bytes(ptrs[0], 0x1000, &code) };

        let mut interp = Interp::new(lab.create_vcpu(VcpuId::new(0), entry));
        let target = 0x20_0040.into();
        interp.write(target, 0x1357_9bdf);
        assert_eq!(interp.read(target), 0x1357_9bdf);

        // SAFETY: `ptrs[1]` maps `[0, 2 MiB)` and the vCPU is stopped in userspace.
        let host_val = unsafe { guest::read_u32(ptrs[1], 0x40) };
        assert_eq!(host_val, 0x1357_9bdf);
        assert_eq!(interp.mmio_exits(), 0);
    }
}
