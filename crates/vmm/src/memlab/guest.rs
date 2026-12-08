//! 32-bit flat protected-mode guest helpers and minimal test VM harness.

use std::ptr::{NonNull, copy_nonoverlapping};

use iced_x86::IcedError;
use iced_x86::code_asm::{CodeAssembler, dx, eax, edx};
use kvm_bindings::kvm_segment;
use primitive::{Gpa, GpaRange, MemslotId, VcpuId};

use crate::kvm::{KvmContext, KvmVcpu, KvmVm, MemslotFlags, NoIrqchip};
use crate::memlab::backing::{Reservation, SealedMemfd};

/// Guest PIO port for reporting a 32-bit little-endian value (`out dx, eax`).
pub(super) const PORT_REPORT: u16 = 0x600;
/// Guest PIO port for signaling normal test completion (`out dx, eax`).
///
/// Because [`Lab`] uses the in-kernel irqchip, executing `hlt` in the guest blocks inside KVM
/// waiting for an interrupt instead of returning `KVM_EXIT_HLT`. Guests must signal completion
/// through `PORT_DONE`, and tests must never wait for [`crate::kvm::VcpuExit::Hlt`].
pub(super) const PORT_DONE: u16 = 0x604;
/// Guest PIO port for receiving the next command opcode in [`crate::memlab::interp::Interp`].
pub(super) const PORT_GATE: u16 = 0x608;
/// Guest PIO port for receiving 32-bit command arguments in [`crate::memlab::interp::Interp`].
pub(super) const PORT_ARG: u16 = 0x60c;

/// Assembles 32-bit x86 instructions starting at `ip`.
pub(super) fn assemble32(
    ip: u64,
    build: impl FnOnce(&mut CodeAssembler) -> Result<(), IcedError>,
) -> Vec<u8> {
    let mut asm = CodeAssembler::new(32).unwrap();
    build(&mut asm).unwrap();
    asm.assemble(ip).unwrap()
}

/// Emits `mov edx, port; out dx, eax`.
pub(super) fn emit_out_eax(asm: &mut CodeAssembler, port: u16) -> Result<(), IcedError> {
    asm.mov(edx, u32::from(port))?;
    asm.out(dx, eax)
}

/// Configures `vcpu` for 32-bit flat protected mode (paging disabled) starting at `entry`.
pub(super) fn enter_flat_protected_mode(vcpu: &KvmVcpu, entry: Gpa) {
    let code_seg = kvm_segment {
        base: 0,
        limit: 0xffff_ffff,
        selector: 0x8,
        type_: 0xb,
        present: 1,
        dpl: 0,
        db: 1,
        s: 1,
        l: 0,
        g: 1,
        avl: 0,
        unusable: 0,
        padding: 0,
    };
    let data_seg = kvm_segment {
        base: 0,
        limit: 0xffff_ffff,
        selector: 0x10,
        type_: 0x3,
        present: 1,
        dpl: 0,
        db: 1,
        s: 1,
        l: 0,
        g: 1,
        avl: 0,
        unusable: 0,
        padding: 0,
    };

    let mut sregs = vcpu.sregs().unwrap();
    sregs.cs = code_seg;
    sregs.ds = data_seg;
    sregs.es = data_seg;
    sregs.fs = data_seg;
    sregs.gs = data_seg;
    sregs.ss = data_seg;
    sregs.cr0 |= 1; // CR0.PE: protected mode, paging off.
    vcpu.set_sregs(&sregs).unwrap();

    let mut regs = vcpu.regs().unwrap();
    regs.rip = entry.raw();
    regs.rflags = 2;
    regs.rsp = 0x8000;
    vcpu.set_regs(&regs).unwrap();
}

/// Initial memslot description passed to [`Lab::new`].
pub(super) struct InitialSlot {
    pub(super) slot: MemslotId,
    pub(super) gpa: GpaRange,
    pub(super) res_offset: usize,
    pub(super) file_offset: u64,
}

/// Minimal testbed harness owning a KVM VM, its virtual address reservation, and its `memfd`.
///
/// Field declaration order ensures `vm` is dropped before `reservation` is unmapped and `memfd`
/// is closed. Callers that spawn vCPU threads must join them before `Lab` is dropped (e.g. using
/// `std::thread::scope`).
pub(super) struct Lab {
    vm: KvmVm,
    reservation: Reservation,
    memfd: SealedMemfd,
}

impl Lab {
    /// Creates a VM, runs `configure` before memslot registration, maps and registers all
    /// `initial_slots` before `create_irqchip`, and returns the harness alongside the host pointer
    /// for each initial slot in order.
    pub(super) fn new(
        name: &str,
        memfd_size: u64,
        reservation_len: usize,
        initial_slots: &[InitialSlot],
        configure: impl FnOnce(&KvmVm<NoIrqchip>),
    ) -> (Self, Vec<NonNull<u8>>) {
        let ctx = KvmContext::from_dev_path("/dev/kvm").unwrap();
        let vm = KvmVm::create(&ctx).unwrap();
        configure(&vm);
        let memfd = SealedMemfd::new(name, memfd_size);
        let mut reservation = Reservation::new(reservation_len);

        let mut ptrs = Vec::with_capacity(initial_slots.len());
        for spec in initial_slots {
            let len = usize::try_from(spec.gpa.len()).unwrap();
            let host = reservation.map_shared(spec.res_offset, &memfd, spec.file_offset, len);
            // SAFETY: `reservation` is stored in `Lab` after `vm` so every mapped region remains
            // valid until `vm` is dropped (and `Reservation` never unmaps sub-ranges).
            unsafe { vm.set_memslot(spec.slot, spec.gpa, host, MemslotFlags::default()) }.unwrap();
            ptrs.push(host);
        }

        let vm = vm.create_irqchip().unwrap();
        let lab = Self {
            vm,
            reservation,
            memfd,
        };
        (lab, ptrs)
    }

    pub(super) fn vm(&self) -> &KvmVm {
        &self.vm
    }

    pub(super) fn memfd(&self) -> &SealedMemfd {
        &self.memfd
    }

    pub(super) fn map_shared(
        &mut self,
        offset: usize,
        file_offset: u64,
        len: usize,
    ) -> NonNull<u8> {
        self.reservation
            .map_shared(offset, &self.memfd, file_offset, len)
    }

    pub(super) fn create_vcpu(&self, id: VcpuId, entry: Gpa) -> KvmVcpu {
        let vcpu = self.vm.create_vcpu(id).unwrap();
        enter_flat_protected_mode(&vcpu, entry);
        vcpu
    }
}

/// Copies `bytes` into a mapped region at `base + offset`.
///
/// # Safety
/// `base.as_ptr().add(offset)..base.as_ptr().add(offset + bytes.len())` must lie within a valid
/// writable mapping not concurrently mutated by another thread or vCPU.
pub(super) unsafe fn write_bytes(base: NonNull<u8>, offset: usize, bytes: &[u8]) {
    // SAFETY: Caller guarantees the destination range is mapped, writable, and unaliased.
    unsafe {
        copy_nonoverlapping(bytes.as_ptr(), base.as_ptr().add(offset), bytes.len());
    }
}

/// Reads an aligned `u32` from a mapped region at `base + offset` using a volatile load.
///
/// # Safety
/// `base.as_ptr().add(offset)..base.as_ptr().add(offset + 4)` must lie within a valid readable
/// mapping.
pub(super) unsafe fn read_u32(base: NonNull<u8>, offset: usize) -> u32 {
    // SAFETY: Caller guarantees `base + offset` lies within a valid mapped allocation.
    let ptr = unsafe { base.as_ptr().add(offset) };
    assert!(
        (ptr as usize).is_multiple_of(align_of::<u32>()),
        "unaligned u32 read at offset {offset:#x}"
    );
    // SAFETY: Alignment was asserted above and caller guarantees 4 readable mapped bytes.
    unsafe { ptr.cast::<u32>().read_volatile() }
}

#[cfg(test)]
mod tests {
    use iced_x86::code_asm::eax;
    use primitive::{Gpa, GpaRange, MemslotId, PioPort, VcpuId};

    use super::{InitialSlot, Lab, PORT_REPORT, assemble32, emit_out_eax, write_bytes};
    use crate::kvm::VcpuExit;

    #[test]
    fn flat_protected_mode_smoke() {
        let entry = Gpa::new(0x1000);
        let (lab, ptrs) = Lab::new(
            "memlab-smoke",
            0x10_0000,
            0x10_0000,
            &[InitialSlot {
                slot: MemslotId::new(0),
                gpa: GpaRange::from_start_len(Gpa::new(0), 0x10_0000).unwrap(),
                res_offset: 0,
                file_offset: 0,
            }],
            |_| {},
        );

        let code = assemble32(entry.raw(), |a| {
            a.mov(eax, 0x1234_5678_u32)?;
            emit_out_eax(a, PORT_REPORT)?;
            a.hlt()
        });
        // SAFETY: `ptrs[0]` maps `[0, 0x10_0000)`, and no vCPU is running yet.
        unsafe { write_bytes(ptrs[0], 0x1000, &code) };

        let mut vcpu = lab.create_vcpu(VcpuId::new(0), entry);

        match vcpu.run().unwrap() {
            VcpuExit::IoOut { port, data } => {
                assert_eq!(port, PioPort::new(PORT_REPORT));
                assert_eq!(data, 0x1234_5678_u32.to_le_bytes());
            }
            other => panic!("expected IoOut on PORT_REPORT, got {other:?}"),
        }
    }
}
