use std::sync::atomic::{AtomicU8, Ordering};

use kvm_bindings::{
    CpuId, Msrs, kvm_debugregs, kvm_fpu, kvm_lapic_state, kvm_mp_state, kvm_regs, kvm_run,
    kvm_sregs, kvm_vcpu_events, kvm_xcrs, kvm_xsave,
};
use kvm_ioctls::VcpuFd;
use primitive::{Gpa, PioPort, VcpuId};

use crate::kvm::error::{KvmError, KvmOp, kvm_op};

/// Exclusive owner of a KVM vCPU file descriptor (`Send` to the dedicated vCPU thread).
pub(crate) struct KvmVcpu {
    id: VcpuId,
    fd: VcpuFd,
}

/// Owned or borrowed vCPU exit reason returned by [`KvmVcpu::run`].
///
/// Read buffers (`IoIn`, `MmioRead`) borrow from the underlying `kvm_run` mmap and must be
/// filled before calling `run` again, which is enforced by the borrow checker.
#[derive(Debug)]
pub(crate) enum VcpuExit<'a> {
    IoIn {
        port: PioPort,
        data: &'a mut [u8],
    },
    IoOut {
        port: PioPort,
        data: &'a [u8],
    },
    MmioRead {
        addr: Gpa,
        data: &'a mut [u8],
    },
    MmioWrite {
        addr: Gpa,
        data: &'a [u8],
    },
    /// `KVM_RUN` returned `EINTR` because a kick (or another signal) arrived; callers must
    /// re-check their pending requests on every `Interrupted` (see `kick` module docs).
    /// `KVM_RUN` returned `EINTR` (kick signal or `immediate_exit`); `complete_userspace_io` is
    /// guaranteed finished and `immediate_exit` has been cleared.
    Interrupted,
    /// `KVM_RUN` returned `EAGAIN` (transient kernel retry, e.g. AP INIT/SIPI transition);
    /// re-enter `KVM_RUN` immediately without clearing `immediate_exit`.
    Again,
    Hlt,
    Shutdown,
    SystemEvent {
        event_type: u32,
    },
    FailEntry {
        hardware_entry_failure_reason: u64,
        cpu: u32,
    },
    InternalError,
    Unhandled {
        reason: String,
    },
}

impl KvmVcpu {
    pub(crate) fn new(id: VcpuId, fd: VcpuFd) -> Self {
        Self { id, fd }
    }

    pub(crate) fn id(&self) -> VcpuId {
        self.id
    }

    /// Returns a pointer to `kvm_run.immediate_exit` viewed as an [`AtomicU8`].
    ///
    /// The pointer stays valid for the lifetime of this `KvmVcpu` because `VcpuFd` keeps its
    /// `kvm_run` mmap at a fixed address until dropped.
    pub(super) fn immediate_exit_ptr(&mut self) -> *const AtomicU8 {
        let run: *mut kvm_run = self.fd.get_kvm_run();
        // SAFETY: `run` points to the live `kvm_run` mmap; `&raw mut` creates no reference, and
        // `AtomicU8` has the same size and alignment as `u8`.
        unsafe { (&raw mut (*run).immediate_exit).cast::<AtomicU8>() }
    }

    pub(crate) fn run(&mut self) -> Result<VcpuExit<'_>, KvmError> {
        let immediate_exit = self.immediate_exit_ptr();
        let exit = match self.fd.run() {
            Ok(exit) => exit,
            Err(err) if err.errno() == libc::EAGAIN => return Ok(VcpuExit::Again),
            Err(err) if err.errno() == libc::EINTR => {
                // SAFETY: `immediate_exit` points to `kvm_run.immediate_exit` for this live
                // `VcpuFd`. Clearing only on `EINTR` (never on normal exits or `EAGAIN`)
                // ensures a kick arriving while the vCPU is in userspace is not lost before
                // the next `KVM_RUN`.
                unsafe { (*immediate_exit).store(0, Ordering::Relaxed) };
                return Ok(VcpuExit::Interrupted);
            }
            Err(err) => return Err(kvm_op(KvmOp::Run)(err)),
        };
        Ok(match exit {
            kvm_ioctls::VcpuExit::IoIn(port, data) => VcpuExit::IoIn {
                port: PioPort::new(port),
                data,
            },
            kvm_ioctls::VcpuExit::IoOut(port, data) => VcpuExit::IoOut {
                port: PioPort::new(port),
                data,
            },
            kvm_ioctls::VcpuExit::MmioRead(addr, data) => VcpuExit::MmioRead {
                addr: Gpa::new(addr),
                data,
            },
            kvm_ioctls::VcpuExit::MmioWrite(addr, data) => VcpuExit::MmioWrite {
                addr: Gpa::new(addr),
                data,
            },
            kvm_ioctls::VcpuExit::Hlt => VcpuExit::Hlt,
            kvm_ioctls::VcpuExit::Shutdown => VcpuExit::Shutdown,
            kvm_ioctls::VcpuExit::SystemEvent(event_type, _) => {
                VcpuExit::SystemEvent { event_type }
            }
            kvm_ioctls::VcpuExit::FailEntry(hardware_entry_failure_reason, cpu) => {
                VcpuExit::FailEntry {
                    hardware_entry_failure_reason,
                    cpu,
                }
            }
            kvm_ioctls::VcpuExit::InternalError => VcpuExit::InternalError,
            other => VcpuExit::Unhandled {
                reason: format!("{other:?}"),
            },
        })
    }

    pub(crate) fn regs(&self) -> Result<kvm_regs, KvmError> {
        self.fd.get_regs().map_err(kvm_op(KvmOp::GetRegs))
    }

    pub(crate) fn set_regs(&self, regs: &kvm_regs) -> Result<(), KvmError> {
        self.fd.set_regs(regs).map_err(kvm_op(KvmOp::SetRegs))
    }

    pub(crate) fn sregs(&self) -> Result<kvm_sregs, KvmError> {
        self.fd.get_sregs().map_err(kvm_op(KvmOp::GetSregs))
    }

    pub(crate) fn set_sregs(&self, sregs: &kvm_sregs) -> Result<(), KvmError> {
        self.fd.set_sregs(sregs).map_err(kvm_op(KvmOp::SetSregs))
    }

    pub(crate) fn set_fpu(&self, fpu: &kvm_fpu) -> Result<(), KvmError> {
        self.fd.set_fpu(fpu).map_err(kvm_op(KvmOp::SetFpu))
    }

    pub(crate) fn lapic(&self) -> Result<kvm_lapic_state, KvmError> {
        self.fd.get_lapic().map_err(kvm_op(KvmOp::GetLapic))
    }

    pub(crate) fn set_lapic(&self, lapic: &kvm_lapic_state) -> Result<(), KvmError> {
        self.fd.set_lapic(lapic).map_err(kvm_op(KvmOp::SetLapic))
    }

    pub(crate) fn mp_state(&self) -> Result<kvm_mp_state, KvmError> {
        self.fd.get_mp_state().map_err(kvm_op(KvmOp::GetMpState))
    }

    pub(crate) fn set_mp_state(&self, mp_state: kvm_mp_state) -> Result<(), KvmError> {
        self.fd
            .set_mp_state(mp_state)
            .map_err(kvm_op(KvmOp::SetMpState))
    }

    pub(crate) fn set_cpuid2(&self, cpuid: &CpuId) -> Result<(), KvmError> {
        self.fd.set_cpuid2(cpuid).map_err(kvm_op(KvmOp::SetCpuid2))
    }

    pub(crate) fn msrs(&self, msrs: &mut Msrs) -> Result<usize, KvmError> {
        self.fd.get_msrs(msrs).map_err(kvm_op(KvmOp::GetMsrs))
    }

    pub(crate) fn set_msrs(&self, msrs: &Msrs) -> Result<usize, KvmError> {
        self.fd.set_msrs(msrs).map_err(kvm_op(KvmOp::SetMsrs))
    }

    pub(crate) fn xsave(&self) -> Result<kvm_xsave, KvmError> {
        self.fd.get_xsave().map_err(kvm_op(KvmOp::GetXsave))
    }

    pub(crate) fn xcrs(&self) -> Result<kvm_xcrs, KvmError> {
        self.fd.get_xcrs().map_err(kvm_op(KvmOp::GetXcrs))
    }

    pub(crate) fn debug_regs(&self) -> Result<kvm_debugregs, KvmError> {
        self.fd
            .get_debug_regs()
            .map_err(kvm_op(KvmOp::GetDebugRegs))
    }

    pub(crate) fn vcpu_events(&self) -> Result<kvm_vcpu_events, KvmError> {
        self.fd
            .get_vcpu_events()
            .map_err(kvm_op(KvmOp::GetVcpuEvents))
    }

    pub(crate) fn tsc_khz(&self) -> Result<u32, KvmError> {
        self.fd.get_tsc_khz().map_err(kvm_op(KvmOp::GetTscKhz))
    }

    /// Notifies KVM that this vCPU was paused so the guest pvclock sets `PVCLOCK_GUEST_STOPPED`
    /// and avoids false soft-lockup reports on resume (`linux/arch/x86/kvm/x86.c`).
    ///
    /// Returns `Ok(())` on `EINVAL`, which KVM returns when the guest has not activated pvclock.
    pub(crate) fn kvmclock_ctrl(&self) -> Result<(), KvmError> {
        match self.fd.kvmclock_ctrl() {
            Ok(()) => Ok(()),
            Err(err) if err.errno() == libc::EINVAL => Ok(()),
            Err(err) => Err(kvm_op(KvmOp::KvmclockCtrl)(err)),
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use primitive::{Gpa, GpaRange, MemslotId, PioPort, VcpuId};

    use super::{KvmVcpu, VcpuExit};
    use crate::kvm::context::KvmContext;
    use crate::kvm::vm::tests::TestPage;
    use crate::kvm::vm::{KvmVm, MemslotFlags};

    fn assert_send<T: Send>() {}

    pub(in crate::kvm) fn setup_real_mode_vcpu(code: &[u8]) -> (KvmVm, TestPage, KvmVcpu) {
        let ctx = KvmContext::from_dev_path("/dev/kvm").unwrap();
        let vm = KvmVm::create(&ctx).unwrap();
        let mut page = TestPage::alloc_page();
        page.write_bytes(code);

        let range = GpaRange::from_start_len(Gpa::new(0x1000), 0x1000).unwrap();
        // SAFETY: `page` stays alive and mapped in the returned tuple alongside `vm`
        // across `create_irqchip` and for the lifetime of the test.
        unsafe {
            vm.set_memslot(
                MemslotId::new(0),
                range,
                page.ptr(),
                MemslotFlags::default(),
            )
        }
        .unwrap();

        let vm = vm.create_irqchip().unwrap();
        let vcpu = vm.create_vcpu(VcpuId::new(0)).unwrap();
        let mut sregs = vcpu.sregs().unwrap();
        sregs.cs.base = 0;
        sregs.cs.selector = 0;
        vcpu.set_sregs(&sregs).unwrap();

        let mut regs = vcpu.regs().unwrap();
        regs.rip = 0x1000;
        regs.rflags = 2;
        vcpu.set_regs(&regs).unwrap();

        (vm, page, vcpu)
    }

    #[test]
    fn kvm_vcpu_is_send() {
        assert_send::<KvmVcpu>();
    }

    #[test]
    fn real_mode_pio_out_smoke() {
        // mov dx, 0x3f8; mov al, 'A'; out dx, al; hlt
        let code = [0xba, 0xf8, 0x03, 0xb0, 0x41, 0xee, 0xf4];
        let (_vm, _page, mut vcpu) = setup_real_mode_vcpu(&code);

        match vcpu.run().unwrap() {
            VcpuExit::IoOut { port, data } => {
                assert_eq!(port, PioPort::new(0x3f8));
                assert_eq!(data, [0x41]);
            }
            other => panic!("expected IoOut, got {other:?}"),
        }
    }

    #[test]
    fn real_mode_pio_in_then_out_smoke() {
        // mov dx, 0x3f8; in al, dx; mov dx, 0x3f9; out dx, al; hlt
        let code = [0xba, 0xf8, 0x03, 0xec, 0xba, 0xf9, 0x03, 0xee, 0xf4];
        let (_vm, _page, mut vcpu) = setup_real_mode_vcpu(&code);

        match vcpu.run().unwrap() {
            VcpuExit::IoIn { port, data } => {
                assert_eq!(port, PioPort::new(0x3f8));
                assert_eq!(data.len(), 1);
                data[0] = 0x5a;
            }
            other => panic!("expected IoIn, got {other:?}"),
        }

        match vcpu.run().unwrap() {
            VcpuExit::IoOut { port, data } => {
                assert_eq!(port, PioPort::new(0x3f9));
                assert_eq!(data, [0x5a]);
            }
            other => panic!("expected IoOut, got {other:?}"),
        }
    }
}
