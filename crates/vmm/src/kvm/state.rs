//! What KVM keeps of a machine that stands still, as data that can be written down, and a new
//! machine made to continue from it.
//!
//! Some of what KVM keeps for one part of a vCPU depends on another part, or changes it. That is
//! what the order of the steps in [`KvmVcpu::capture`] and [`KvmVcpu::restore`] is about; the
//! reasons are in `docs/drafts/lifecycle-survey/linux-kvm.md`, sections 2 and 3.3.

use std::fmt::{self, Debug, Formatter};
use std::sync::Arc;

use kvm_bindings::{
    KVM_IRQCHIP_IOAPIC, KVM_IRQCHIP_PIC_MASTER, KVM_IRQCHIP_PIC_SLAVE, KVM_REG_GUEST_SSP, KVMIO,
    Msrs, kvm_debugregs, kvm_irqchip, kvm_lapic_state, kvm_mp_state, kvm_msr_entry, kvm_one_reg,
    kvm_pit_state2, kvm_regs, kvm_sregs, kvm_vcpu_events, kvm_x86_reg_kvm, kvm_xcrs, kvm_xsave,
};
use primitive::Blob;
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use vmm_sys_util::{ioctl, ioctl_ior_nr, ioctl_iow_nr};
use zerocopy::{FromBytes, Immutable, IntoBytes};

use crate::kvm::clock::{FrozenClock, FrozenTsc, MSR_IA32_TSC, MSR_IA32_TSC_DEADLINE};
use crate::kvm::error::{KvmError, KvmOp, kvm_op};
use crate::kvm::vcpu::KvmVcpu;
use crate::kvm::vm::KvmVm;

const MSR_KVM_WALL_CLOCK: u32 = 0x11;
const MSR_KVM_WALL_CLOCK_NEW: u32 = 0x4b56_4d00;

/// Of the MSRs KVM lists, those that are not saved like the others.
const MSRS_LEFT_OUT: [u32; 4] = [
    // These are part of the clock of a vCPU.
    MSR_IA32_TSC,
    MSR_IA32_TSC_DEADLINE,
    // Writing these has KVM write the time of day into guest memory, once. Linux does so each time
    // it wants to know, so what is there now is of no use to it.
    MSR_KVM_WALL_CLOCK,
    MSR_KVM_WALL_CLOCK_NEW,
];

/// The MSRs of Hyper-V, which guests do not find out about, and so do not use.
const HYPERV_MSRS: std::ops::Range<u32> = 0x4000_0000..0x4000_0200;

/// MTRRs: the variable ones, the fixed ones, and the default type. KVM does not list them.
const MTRRS: [std::ops::RangeInclusive<u32>; 5] = [
    0x200..=0x20f,
    0x250..=0x250,
    0x258..=0x259,
    0x268..=0x26f,
    0x2ff..=0x2ff,
];

/// The machine check banks, of 4 registers each. KVM does not list them either.
const MACHINE_CHECK_MSRS: std::ops::Range<u32> = 0x400..0x400 + 4 * 32;

/// KVM takes fewer than 256 MSRs at a time.
const MSRS_AT_ONCE: usize = 128;

const CR4_VMXE: u64 = 1 << 13;
const EFER_SVME: u64 = 1 << 12;

/// How much the speed of a TSC may differ from what KVM still calls the same, in millionths
/// (`tsc_tolerance_ppm`). The host measures it at boot, if the CPU does not tell.
const TSC_TOLERANCE_PPM: u64 = 250;

ioctl_ior_nr!(KVM_GET_XSAVE2, KVMIO, 0xcf, kvm_xsave);
ioctl_iow_nr!(KVM_SET_XSAVE, KVMIO, 0xa5, kvm_xsave);
ioctl_iow_nr!(KVM_GET_ONE_REG, KVMIO, 0xab, kvm_one_reg);
ioctl_iow_nr!(KVM_SET_ONE_REG, KVMIO, 0xac, kvm_one_reg);

/// Why the state of a machine cannot be captured or restored.
#[derive(Debug, thiserror::Error)]
pub(crate) enum StateError {
    #[error(transparent)]
    Kvm(#[from] KvmError),
    #[error("the guest runs virtual machines of its own, whose state is not supported")]
    Nested,
    #[error("KVM does not accept {value:#x} for MSR {index:#x}")]
    Msr { index: u32, value: u64 },
    #[error("the extended state has {actual} bytes instead of {expected}")]
    ExtendedState { actual: usize, expected: usize },
    #[error("the TSC of this host runs at {actual} kHz instead of {expected} kHz")]
    TscSpeed { actual: u32, expected: u32 },
}

/// What there is to save of each vCPU, which is the same for all of a VM.
#[derive(Debug)]
pub(super) struct StateLayout {
    pub msrs: Arc<[u32]>,
    /// Bytes that `KVM_GET_XSAVE2` writes.
    pub xsave_size: usize,
}

/// Returns the MSRs to save, given those that KVM lists.
pub(super) fn state_msrs(listed: &[u32]) -> Arc<[u32]> {
    let listed = listed.iter().copied();
    listed
        .filter(|index| !MSRS_LEFT_OUT.contains(index) && !HYPERV_MSRS.contains(index))
        .chain(MTRRS.into_iter().flatten())
        .chain(MACHINE_CHECK_MSRS)
        .collect()
}

/// A structure that KVM fills in and takes back, written down as its bytes.
#[derive(Clone, Copy)]
pub(crate) struct Raw<T>(pub T);

impl<T: IntoBytes + Immutable> PartialEq for Raw<T> {
    fn eq(&self, other: &Self) -> bool {
        self.0.as_bytes() == other.0.as_bytes()
    }
}

impl<T: IntoBytes + Immutable> Eq for Raw<T> {}

impl<T: IntoBytes + Immutable> Debug for Raw<T> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        Blob::from(self.0.as_bytes()).fmt(f)
    }
}

impl<T: IntoBytes + Immutable> Serialize for Raw<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Blob::from(self.0.as_bytes()).serialize(serializer)
    }
}

impl<'de, T: FromBytes> Deserialize<'de> for Raw<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let bytes = Blob::deserialize(deserializer)?;
        let value = T::read_from_bytes(bytes.as_slice()).map_err(|_| {
            D::Error::custom(format_args!(
                "expected {} bytes, got {}",
                size_of::<T>(),
                bytes.as_slice().len()
            ))
        })?;
        Ok(Self(value))
    }
}

/// The state of a vCPU that stands still, except for its CPUID, which it was created with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct VcpuState {
    mp_state: Raw<kvm_mp_state>,
    regs: Raw<kvm_regs>,
    sregs: Raw<kvm_sregs>,
    xsave: Blob,
    xcrs: Raw<kvm_xcrs>,
    debug_regs: Raw<kvm_debugregs>,
    lapic: Raw<kvm_lapic_state>,
    msrs: Vec<(u32, u64)>,
    /// The shadow stack pointer, if the vCPU has one.
    ssp: Option<u64>,
    events: Raw<kvm_vcpu_events>,
    /// What the guest reads from the TSC, and how fast it counts.
    tsc: u64,
    tsc_khz: u32,
    /// 0 if there is none.
    tsc_deadline: u64,
}

/// The state of a VM that stands still, besides its vCPUs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct VmState {
    kvmclock: u64,
    pit: Raw<kvm_pit_state2>,
    pic_master: Raw<kvm_irqchip>,
    pic_slave: Raw<kvm_irqchip>,
    ioapic: Raw<kvm_irqchip>,
}

impl KvmVm {
    /// Returns the state of the VM, whose clocks stopped at `frozen`. Nothing may run or raise
    /// interrupts anymore.
    pub(crate) fn capture(&self, frozen: &FrozenClock) -> Result<VmState, KvmError> {
        Ok(VmState {
            kvmclock: frozen.kvmclock(),
            pit: Raw(*frozen.pit()),
            pic_master: Raw(self.irqchip(KVM_IRQCHIP_PIC_MASTER)?),
            pic_slave: Raw(self.irqchip(KVM_IRQCHIP_PIC_SLAVE)?),
            ioapic: Raw(self.irqchip(KVM_IRQCHIP_IOAPIC)?),
        })
    }

    /// Gives the interrupt controllers of a new VM the state they had. All vCPUs must have theirs,
    /// because an interrupt that is pending goes on to them at once.
    pub(crate) fn restore_irqchips(&self, state: &VmState) -> Result<(), KvmError> {
        let chips = [
            (KVM_IRQCHIP_PIC_MASTER, &state.pic_master),
            (KVM_IRQCHIP_PIC_SLAVE, &state.pic_slave),
            (KVM_IRQCHIP_IOAPIC, &state.ioapic),
        ];
        for (chip_id, chip) in chips {
            self.set_irqchip(&kvm_irqchip { chip_id, ..chip.0 })?;
        }
        Ok(())
    }
}

impl VmState {
    /// Returns the clocks of the VM as if they had just stopped, to go on from there.
    pub(crate) fn frozen_clock(&self) -> FrozenClock {
        FrozenClock::at_present(self.kvmclock, self.pit.0)
    }
}

impl KvmVcpu {
    /// Returns the state of the vCPU, which has parked. All others must have too, because they
    /// could still interrupt this one otherwise. The clocks stopped at `frozen`.
    pub(crate) fn capture(&self, frozen: FrozenTsc) -> Result<VcpuState, StateError> {
        // Handles an INIT or SIPI that is pending, which changes all the rest.
        let mp_state = self.mp_state()?;
        let sregs = self.sregs()?;
        if sregs.cr4 & CR4_VMXE != 0 || sregs.efer & EFER_SVME != 0 {
            return Err(StateError::Nested);
        }
        // Before the extended state: reading some of these has KVM swap the FPU state of the guest in
        // and out, after which the extended state includes PKRU even if that is 0. This way, a vCPU
        // that has not run yet looks the same each time.
        let msrs = self.state_msrs()?;
        let ssp = self.ssp()?;
        Ok(VcpuState {
            mp_state: Raw(mp_state),
            regs: Raw(self.regs()?),
            sregs: Raw(sregs),
            xsave: self.xsave()?,
            xcrs: Raw(self.fd().get_xcrs().map_err(kvm_op(KvmOp::GetXcrs))?),
            debug_regs: Raw(self
                .fd()
                .get_debug_regs()
                .map_err(kvm_op(KvmOp::GetDebugRegs))?),
            lapic: Raw(self.lapic()?),
            msrs,
            ssp,
            events: Raw(self
                .fd()
                .get_vcpu_events()
                .map_err(kvm_op(KvmOp::GetVcpuEvents))?),
            tsc: self.frozen_tsc(frozen)?,
            tsc_khz: self.tsc_khz()?,
            tsc_deadline: self.clock.deadline(),
        })
    }

    /// Gives a new vCPU `state`. It must have its CPUID, and guest memory its content.
    ///
    /// The vCPU then counts as parked since `frozen`, so its clock has yet to be started.
    pub(crate) fn restore(
        &mut self,
        state: &VcpuState,
        frozen: FrozenTsc,
    ) -> Result<(), StateError> {
        let tsc_khz = self.tsc_khz()?;
        if !is_same_speed(tsc_khz, state.tsc_khz) {
            return Err(StateError::TscSpeed {
                actual: tsc_khz,
                expected: state.tsc_khz,
            });
        }
        self.set_regs(&state.regs.0)?;
        self.set_sregs(&state.sregs.0)?;
        self.set_mp_state(state.mp_state.0)?;
        self.set_xsave(&state.xsave)?;
        self.fd()
            .set_xcrs(&state.xcrs.0)
            .map_err(kvm_op(KvmOp::SetXcrs))?;
        self.fd()
            .set_debug_regs(&state.debug_regs.0)
            .map_err(kvm_op(KvmOp::SetDebugRegs))?;
        self.set_lapic(&state.lapic.0)?;
        self.set_state_msrs(&state.msrs)?;
        if let Some(ssp) = state.ssp {
            self.set_ssp(ssp)?;
        }
        self.restore_clock(state.tsc, state.tsc_deadline, frozen)?;
        // Last, because setting the registers drops an exception that is pending.
        self.fd()
            .set_vcpu_events(&state.events.0)
            .map_err(kvm_op(KvmOp::SetVcpuEvents))?;
        Ok(())
    }

    fn xsave(&self) -> Result<Blob, KvmError> {
        let mut bytes = vec![0_u8; self.layout.xsave_size];
        // SAFETY: KVM writes as many bytes as `KVM_CAP_XSAVE2` says, which is what `bytes` has.
        let ret =
            unsafe { ioctl::ioctl_with_mut_ptr(self.fd(), KVM_GET_XSAVE2(), bytes.as_mut_ptr()) };
        if ret != 0 {
            return Err(kvm_op(KvmOp::GetXsave)(kvm_ioctls::Error::last()));
        }
        Ok(bytes.into())
    }

    fn set_xsave(&self, xsave: &Blob) -> Result<(), StateError> {
        let bytes = xsave.as_slice();
        let expected = self.layout.xsave_size;
        if bytes.len() != expected {
            return Err(StateError::ExtendedState {
                actual: bytes.len(),
                expected,
            });
        }
        // SAFETY: KVM reads as many bytes as `KVM_CAP_XSAVE2` says, which is what `bytes` has.
        let ret = unsafe { ioctl::ioctl_with_ptr(self.fd(), KVM_SET_XSAVE(), bytes.as_ptr()) };
        if ret != 0 {
            return Err(kvm_op(KvmOp::SetXsave)(kvm_ioctls::Error::last()).into());
        }
        Ok(())
    }

    /// Reads the MSRs to save, except for those that KVM lists but this vCPU does not have.
    fn state_msrs(&self) -> Result<Vec<(u32, u64)>, KvmError> {
        let mut values = Vec::with_capacity(self.layout.msrs.len());
        let mut left = &*self.layout.msrs;
        while !left.is_empty() {
            let (now, later) = left.split_at(left.len().min(MSRS_AT_ONCE));
            let mut msrs = msr_list(now.iter().map(|&index| (index, 0)));
            let read = self.msrs(&mut msrs)?;
            let entries = &msrs.as_slice()[..read];
            values.extend(entries.iter().map(|entry| (entry.index, entry.data)));
            // KVM stops at the first one it cannot read.
            left = if read < now.len() {
                &left[read + 1..]
            } else {
                later
            };
        }
        Ok(values)
    }

    fn set_state_msrs(&self, values: &[(u32, u64)]) -> Result<(), StateError> {
        let mut left = values;
        while !left.is_empty() {
            let (now, later) = left.split_at(left.len().min(MSRS_AT_ONCE));
            let written = self.set_msrs(&msr_list(now.iter().copied()))?;
            let Some(&(index, value)) = now.get(written) else {
                left = later;
                continue;
            };
            // Fine if it is one that never changes.
            let mut msr = msr_list([(index, 0)].into_iter());
            if self.msrs(&mut msr)? != 1 || msr.as_slice()[0].data != value {
                return Err(StateError::Msr { index, value });
            }
            left = &left[written + 1..];
        }
        Ok(())
    }

    fn ssp(&self) -> Result<Option<u64>, KvmError> {
        let mut ssp = 0_u64;
        let reg = ssp_reg(&raw mut ssp);
        // SAFETY: KVM writes a `u64` to `ssp`, which outlives the call.
        if unsafe { ioctl::ioctl_with_ref(self.fd(), KVM_GET_ONE_REG(), &reg) } == 0 {
            return Ok(Some(ssp));
        }
        let error = kvm_ioctls::Error::last();
        match error.errno() {
            // The vCPU has no shadow stacks, or KVM does not know of them.
            libc::EINVAL | libc::ENOTTY => Ok(None),
            _ => Err(kvm_op(KvmOp::GetSsp)(error)),
        }
    }

    fn set_ssp(&self, mut ssp: u64) -> Result<(), KvmError> {
        let reg = ssp_reg(&raw mut ssp);
        // SAFETY: KVM reads a `u64` from `ssp`, which outlives the call.
        if unsafe { ioctl::ioctl_with_ref(self.fd(), KVM_SET_ONE_REG(), &reg) } != 0 {
            return Err(kvm_op(KvmOp::SetSsp)(kvm_ioctls::Error::last()));
        }
        Ok(())
    }
}

fn ssp_reg(ssp: *mut u64) -> kvm_one_reg {
    kvm_one_reg {
        id: kvm_x86_reg_kvm(KVM_REG_GUEST_SSP),
        addr: ssp as u64,
    }
}

fn msr_list(values: impl Iterator<Item = (u32, u64)>) -> Msrs {
    let entry = |(index, data)| kvm_msr_entry {
        index,
        data,
        ..Default::default()
    };
    let entries: Vec<_> = values.map(entry).collect();
    Msrs::from_entries(&entries).expect("the list has at most MSRS_AT_ONCE entries")
}

/// Whether a guest can tell two TSCs apart by how fast they count.
fn is_same_speed(a_khz: u32, b_khz: u32) -> bool {
    u64::from(a_khz.abs_diff(b_khz)) * 1_000_000 <= u64::from(b_khz) * TSC_TOLERANCE_PPM
}

#[cfg(test)]
mod tests {
    use kvm_bindings::kvm_msr_entry;
    use primitive::VcpuId;

    use super::{MSRS_AT_ONCE, StateError, VcpuState, VmState, is_same_speed, state_msrs};
    use crate::kvm::{self, KvmContext, KvmVcpu, KvmVm, PausedCycles};

    const MSR_LSTAR: u32 = 0xc000_0082;
    const MSR_MTRR_DEF_TYPE: u32 = 0x2ff;

    fn new_vm(ctx: &KvmContext, vcpus: u32) -> (KvmVm, Vec<KvmVcpu>) {
        let vm = KvmVm::create(ctx).unwrap().create_irqchip().unwrap();
        let vcpus = (0..vcpus)
            .map(|id| {
                let vcpu = vm.create_vcpu(VcpuId::new(id)).unwrap();
                vcpu.set_cpuid2(ctx.supported_cpuid()).unwrap();
                vcpu
            })
            .collect();
        (vm, vcpus)
    }

    fn capture(vm: &KvmVm, vcpus: &mut [KvmVcpu]) -> (VmState, Vec<VcpuState>) {
        for vcpu in vcpus.iter_mut() {
            vcpu.stop_clock().unwrap();
        }
        let clock = vm.freeze_clock().unwrap();
        let tsc = clock.tsc(PausedCycles::default());
        let states = vcpus.iter().map(|vcpu| vcpu.capture(tsc).unwrap());
        let states = states.collect();
        (vm.capture(&clock).unwrap(), states)
    }

    #[test]
    fn a_new_vm_has_the_state_it_was_given() {
        let ctx = KvmContext::from_dev_path("/dev/kvm").unwrap();
        let (vm, mut vcpus) = new_vm(&ctx, 2);
        let mut regs = vcpus[0].regs().unwrap();
        regs.rax = 0x1234_5678_9abc_def0;
        vcpus[0].set_regs(&regs).unwrap();
        let msr = |index, data| kvm_msr_entry {
            index,
            data,
            ..Default::default()
        };
        let entries = [msr(MSR_LSTAR, 0xffff_8000), msr(MSR_MTRR_DEF_TYPE, 0xc06)];
        let msrs = kvm_bindings::Msrs::from_entries(&entries).unwrap();
        assert_eq!(vcpus[1].set_msrs(&msrs).unwrap(), entries.len());
        let saved = capture(&vm, &mut vcpus);
        for entry in entries {
            let expected = (entry.index, entry.data);
            assert!(saved.1[1].msrs.contains(&expected), "{expected:x?}");
        }

        let json = serde_json::to_string(&saved).unwrap();
        let read: (VmState, Vec<VcpuState>) = serde_json::from_str(&json).unwrap();
        assert_eq!(read, saved);

        let (vm, mut vcpus) = new_vm(&ctx, 2);
        let clock = read.0.frozen_clock();
        let tsc = clock.tsc(PausedCycles::default());
        for (vcpu, state) in vcpus.iter_mut().zip(&read.1) {
            vcpu.restore(state, tsc).unwrap();
        }
        vm.restore_irqchips(&read.0).unwrap();
        assert_eq!(vm.capture(&clock).unwrap(), saved.0);
        for (vcpu, state) in vcpus.iter().zip(&saved.1) {
            assert_eq!(vcpu.capture(tsc).unwrap(), *state);
        }

        // The clocks go on from where they were.
        let paused = vm.thaw_clock(&clock, PausedCycles::default()).unwrap();
        for vcpu in &mut vcpus {
            vcpu.start_clock(paused).unwrap();
        }
        let (vm_state, vcpu_states) = capture(&vm, &mut vcpus);
        let passed = vm_state.kvmclock - saved.0.kvmclock;
        assert!(passed < 1_000_000_000, "{passed} ns");
        for (now, before) in vcpu_states.iter().zip(&saved.1) {
            let passed = now.tsc.wrapping_sub(before.tsc);
            assert!(passed < u64::from(before.tsc_khz) * 1000, "{passed}");
        }
        assert_eq!(vcpu_states[0].tsc, vcpu_states[1].tsc);
    }

    #[test]
    fn what_kvm_would_not_restore_is_refused() {
        let ctx = KvmContext::from_dev_path("/dev/kvm").unwrap();
        let (vm, mut vcpus) = new_vm(&ctx, 1);
        let (vm_state, states) = capture(&vm, &mut vcpus);
        let tsc = vm_state.frozen_clock().tsc(PausedCycles::default());
        let restore = |change: fn(&mut VcpuState)| {
            let mut state = states[0].clone();
            change(&mut state);
            let (_vm, mut vcpus) = new_vm(&ctx, 1);
            vcpus[0].restore(&state, tsc)
        };
        restore(|_| {}).unwrap();
        assert!(matches!(
            restore(|state| state.tsc_khz += 10_000),
            Err(StateError::TscSpeed { .. })
        ));
        assert!(matches!(
            restore(|state| state.xsave = [0; 8].as_slice().into()),
            Err(StateError::ExtendedState { .. })
        ));
        // Not a canonical address.
        assert!(matches!(
            restore(|state| state.msrs = vec![(MSR_LSTAR, 1 << 63)]),
            Err(StateError::Msr {
                index: MSR_LSTAR,
                ..
            })
        ));
    }

    #[test]
    fn a_guest_with_guests_is_refused() {
        let ctx = KvmContext::from_dev_path("/dev/kvm").unwrap();
        let (vm, _page, mut vcpu) = kvm::setup_real_mode_vcpu(&[0xf4]);
        vcpu.set_cpuid2(ctx.supported_cpuid()).unwrap();
        let mut sregs = vcpu.sregs().unwrap();
        sregs.cr4 |= super::CR4_VMXE;
        if vcpu.set_sregs(&sregs).is_err() {
            // This host does not offer nested virtualization.
            return;
        }
        vcpu.stop_clock().unwrap();
        let clock = vm.freeze_clock().unwrap();
        let state = vcpu.capture(clock.tsc(PausedCycles::default()));
        assert!(matches!(state, Err(StateError::Nested)), "{state:?}");
    }

    #[test]
    fn msrs_with_a_meaning_of_their_own_are_left_out() {
        let msrs = state_msrs(&[MSR_LSTAR, 0x10, 0x6e0, 0x4000_0002, 0x4b56_4d00]);
        assert_eq!(msrs[0], MSR_LSTAR);
        assert_eq!(msrs[1], 0x200);
        assert!(msrs.len() > MSRS_AT_ONCE);
    }

    #[test]
    fn the_speed_of_a_tsc_may_differ_by_a_measuring_error() {
        assert!(is_same_speed(2_000_000, 2_000_000));
        assert!(is_same_speed(2_000_500, 2_000_000));
        assert!(!is_same_speed(2_000_501, 2_000_000));
        assert!(!is_same_speed(1_999_499, 2_000_000));
        assert!(!is_same_speed(1, 0));
        assert!(is_same_speed(u32::MAX, u32::MAX));
    }
}
