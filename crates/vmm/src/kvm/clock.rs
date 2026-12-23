//! Hides from the guest that time passes while it is paused.
//!
//! KVM lets every clock of a guest run on while no vCPU does. Three things make up for that:
//!
//! - kvmclock and the PIT belong to the VM: [`KvmVm::freeze_clock`] notes the time once every vCPU
//!   has parked, and [`KvmVm::thaw_clock`] goes on from there.
//! - The TSC belongs to each vCPU. Thawing yields the [`PausedCycles`] that all of them have to
//!   leave out, the same number for each, so that their TSCs stay in step.
//! - KVM turns a TSC deadline into host time when it is set, so a vCPU takes it back when it parks
//!   and sets it again once its TSC is right. A deadline that passed in between, before the clock
//!   was frozen, then interrupts at once.
//!
//! A local APIC timer that counts down instead of waiting for a deadline is left alone, so it may
//! fire early by the length of the pause. Stopping it takes writing the whole local APIC, which
//! would lose an interrupt that arrives meanwhile. Linux uses such a timer only if told not to use
//! the deadline.
//!
//! All this takes the TSC of the guest to run at the speed of the host's, which holds as long as
//! nothing calls `KVM_SET_TSC_KHZ`.

use std::arch::x86_64;

use kvm_bindings::{
    KVM_VCPU_TSC_CTRL, KVM_VCPU_TSC_OFFSET, KVMIO, Msrs, kvm_clock_data, kvm_device_attr,
    kvm_msr_entry, kvm_pit_state2,
};
use vmm_sys_util::{ioctl, ioctl_iow_nr};

use crate::kvm::error::{KvmError, KvmOp, kvm_op};
use crate::kvm::vcpu::KvmVcpu;
use crate::kvm::vm::KvmVm;

const MSR_IA32_TSC_DEADLINE: u32 = 0x6e0;

/// Mode of a PIT channel that does not count. KVM itself uses it for a PIT nobody has programmed.
const PIT_MODE_STOPPED: u8 = 0xff;

ioctl_iow_nr!(KVM_SET_DEVICE_ATTR, KVMIO, 0xe1, kvm_device_attr);
ioctl_iow_nr!(KVM_GET_DEVICE_ATTR, KVMIO, 0xe2, kvm_device_attr);

/// TSC cycles that passed while the machine was paused, over all pauses so far.
///
/// A total rather than the length of the last pause, so that a vCPU which slept through a short run
/// between two pauses still ends up right.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PausedCycles(u64);

/// When the clocks of a VM stopped.
#[derive(Debug)]
pub(crate) struct FrozenClock {
    kvmclock: u64,
    host_tsc: u64,
    /// The PIT before it was stopped, if it was running.
    pit: Option<kvm_pit_state2>,
}

/// The TSC deadline of a parked vCPU, or 0 if there is none.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TscDeadline(u64);

fn host_tsc() -> u64 {
    // SAFETY: Every x86-64 CPU has a TSC, and Linux lets processes read it.
    unsafe { x86_64::_rdtsc() }
}

impl KvmVm {
    /// Notes the time and stops the PIT, which interrupts vCPUs whether they run or not.
    ///
    /// For when all vCPUs have parked.
    pub(crate) fn freeze_clock(&self) -> Result<FrozenClock, KvmError> {
        let pit = self.pit()?;
        let running = pit.channels[0].mode != PIT_MODE_STOPPED;
        if running {
            let mut stopped = pit;
            stopped.channels[0].mode = PIT_MODE_STOPPED;
            self.set_pit(&stopped)?;
        }
        let clock = self.clock()?;
        Ok(FrozenClock {
            kvmclock: clock.clock,
            host_tsc: host_tsc(),
            pit: running.then_some(pit),
        })
    }

    /// Has the clocks go on from when they were frozen. Returns `paused` with this pause added,
    /// which every vCPU has to leave out of its TSC before it runs.
    pub(crate) fn thaw_clock(
        &self,
        frozen: &FrozenClock,
        paused: PausedCycles,
    ) -> Result<PausedCycles, KvmError> {
        // Without `KVM_CLOCK_REALTIME`, which would add the time since.
        self.set_clock(&kvm_clock_data {
            clock: frozen.kvmclock,
            ..Default::default()
        })?;
        let cycles = host_tsc().wrapping_sub(frozen.host_tsc);
        if let Some(pit) = &frozen.pit {
            self.set_pit(pit)?;
        }
        Ok(PausedCycles(paused.0.wrapping_add(cycles)))
    }
}

impl KvmVcpu {
    /// Has the TSC, which leaves out `before`, leave out `after` instead.
    pub(crate) fn leave_out_cycles(
        &self,
        before: PausedCycles,
        after: PausedCycles,
    ) -> Result<(), KvmError> {
        if before == after {
            return Ok(());
        }
        let offset = self.tsc_offset()?;
        self.set_tsc_offset(offset.wrapping_sub(after.0.wrapping_sub(before.0)))
    }

    /// Takes back the TSC deadline, including one that has passed but not interrupted the vCPU yet.
    pub(crate) fn take_tsc_deadline(&self) -> Result<TscDeadline, KvmError> {
        let mut msrs = deadline_msr(0);
        if self.msrs(&mut msrs)? != 1 {
            return Err(kvm_op(KvmOp::GetMsrs)(kvm_ioctls::Error::new(libc::EINVAL)));
        }
        let deadline = TscDeadline(msrs.as_slice()[0].data);
        if deadline.0 != 0 {
            self.write_tsc_deadline(0)?;
        }
        Ok(deadline)
    }

    /// Sets a deadline that was taken back. The TSC must be right by now.
    pub(crate) fn restore_tsc_deadline(&self, deadline: TscDeadline) -> Result<(), KvmError> {
        if deadline.0 != 0 {
            self.write_tsc_deadline(deadline.0)?;
        }
        Ok(())
    }

    fn write_tsc_deadline(&self, deadline: u64) -> Result<(), KvmError> {
        if self.set_msrs(&deadline_msr(deadline))? != 1 {
            return Err(kvm_op(KvmOp::SetMsrs)(kvm_ioctls::Error::new(libc::EINVAL)));
        }
        Ok(())
    }

    /// Returns what the TSC of the guest is ahead of the host's, modulo 2^64.
    fn tsc_offset(&self) -> Result<u64, KvmError> {
        let mut offset = 0_u64;
        let attr = tsc_offset_attr(&raw mut offset);
        // SAFETY: KVM writes a `u64` to `offset`, which outlives the call.
        let ret = unsafe { ioctl::ioctl_with_ref(self.fd(), KVM_GET_DEVICE_ATTR(), &attr) };
        if ret != 0 {
            return Err(kvm_op(KvmOp::GetTscOffset)(kvm_ioctls::Error::last()));
        }
        Ok(offset)
    }

    fn set_tsc_offset(&self, mut offset: u64) -> Result<(), KvmError> {
        let attr = tsc_offset_attr(&raw mut offset);
        // SAFETY: KVM reads a `u64` from `offset`, which outlives the call.
        let ret = unsafe { ioctl::ioctl_with_ref(self.fd(), KVM_SET_DEVICE_ATTR(), &attr) };
        if ret != 0 {
            return Err(kvm_op(KvmOp::SetTscOffset)(kvm_ioctls::Error::last()));
        }
        Ok(())
    }
}

fn deadline_msr(deadline: u64) -> Msrs {
    let entry = kvm_msr_entry {
        index: MSR_IA32_TSC_DEADLINE,
        data: deadline,
        ..Default::default()
    };
    Msrs::from_entries(&[entry]).expect("one MSR fits")
}

fn tsc_offset_attr(offset: *mut u64) -> kvm_device_attr {
    kvm_device_attr {
        group: KVM_VCPU_TSC_CTRL,
        attr: KVM_VCPU_TSC_OFFSET.into(),
        addr: offset as u64,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use std::thread;
    use std::time::Duration;

    use kvm_bindings::{Msrs, kvm_msr_entry};
    use primitive::VcpuId;

    use super::{MSR_IA32_TSC_DEADLINE, PIT_MODE_STOPPED, PausedCycles, TscDeadline};
    use crate::kvm::{self, KvmContext, KvmVcpu, KvmVm};

    const MSR_IA32_TSC: u32 = 0x10;
    const PAUSE: Duration = Duration::from_millis(200);

    /// Leaves room for a busy host, and still tells whether a clock has seen a pause.
    const LITTLE: Duration = Duration::from_millis(100);

    /// PIT channel 0 interrupts again and again.
    const PIT_MODE_PERIODIC: u8 = 2;

    fn read_msr(vcpu: &KvmVcpu, index: u32) -> u64 {
        let entry = kvm_msr_entry {
            index,
            ..Default::default()
        };
        let mut msrs = Msrs::from_entries(&[entry]).unwrap();
        assert_eq!(vcpu.msrs(&mut msrs).unwrap(), 1);
        msrs.as_slice()[0].data
    }

    fn cycles(vcpu: &KvmVcpu, time: Duration) -> u64 {
        u64::from(vcpu.tsc_khz().unwrap()) * time.as_millis() as u64
    }

    #[test]
    fn no_clock_sees_a_pause() {
        let ctx = KvmContext::from_dev_path("/dev/kvm").unwrap();
        let vm = KvmVm::create(&ctx).unwrap().create_irqchip().unwrap();
        let vcpus = [0, 1].map(|id| vm.create_vcpu(VcpuId::new(id)).unwrap());
        let mut pit = vm.pit().unwrap();
        pit.channels[0].mode = PIT_MODE_PERIODIC;
        vm.set_pit(&pit).unwrap();

        let mut paused = PausedCycles::default();
        // Only the first vCPU takes note of the first pause.
        for awake in [&vcpus[..1], &vcpus] {
            let before = paused;
            let kvmclock = vm.clock().unwrap().clock;
            let tsc = read_msr(&vcpus[0], MSR_IA32_TSC);

            let frozen = vm.freeze_clock().unwrap();
            assert_eq!(vm.pit().unwrap().channels[0].mode, PIT_MODE_STOPPED);
            thread::sleep(PAUSE);
            paused = vm.thaw_clock(&frozen, paused).unwrap();
            vcpus[0].leave_out_cycles(before, paused).unwrap();
            if awake.len() == 2 {
                vcpus[1]
                    .leave_out_cycles(PausedCycles::default(), paused)
                    .unwrap();
            }

            assert_eq!(vm.pit().unwrap().channels[0].mode, PIT_MODE_PERIODIC);
            let kvmclock = vm.clock().unwrap().clock - kvmclock;
            assert!(u128::from(kvmclock) < LITTLE.as_nanos(), "{kvmclock} ns");
            // A TSC that went backwards makes this huge.
            let tsc = read_msr(&vcpus[0], MSR_IA32_TSC).wrapping_sub(tsc);
            assert!(tsc < cycles(&vcpus[0], LITTLE), "{tsc} cycles");
        }
        assert_eq!(
            vcpus[0].tsc_offset().unwrap(),
            vcpus[1].tsc_offset().unwrap()
        );
    }

    #[test]
    fn a_deadline_is_taken_back_and_set_again() {
        // Local APIC registers: enable it, and have its timer wait for a deadline.
        const APIC_SPURIOUS: usize = 0xf0;
        const APIC_TIMER: usize = 0x320;
        const TIMER_MODE_DEADLINE: i8 = 0b100;

        let (_vm, _page, vcpu) = kvm::setup_real_mode_vcpu(&[0xf4]);
        let ctx = KvmContext::from_dev_path("/dev/kvm").unwrap();
        vcpu.set_cpuid2(ctx.supported_cpuid()).unwrap();
        let mut lapic = vcpu.lapic().unwrap();
        lapic.regs[APIC_SPURIOUS + 1] |= 1;
        lapic.regs[APIC_TIMER] = 0x40;
        lapic.regs[APIC_TIMER + 2] = TIMER_MODE_DEADLINE;
        vcpu.set_lapic(&lapic).unwrap();

        assert_eq!(vcpu.take_tsc_deadline().unwrap().0, 0);
        let deadline = read_msr(&vcpu, MSR_IA32_TSC) + cycles(&vcpu, Duration::from_secs(3600));
        vcpu.restore_tsc_deadline(TscDeadline(deadline)).unwrap();
        assert_eq!(read_msr(&vcpu, MSR_IA32_TSC_DEADLINE), deadline);
        assert_eq!(vcpu.take_tsc_deadline().unwrap().0, deadline);
        assert_eq!(read_msr(&vcpu, MSR_IA32_TSC_DEADLINE), 0);
    }
}
