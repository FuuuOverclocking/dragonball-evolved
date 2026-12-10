//! Immutable KVM state captured upon entering `Guest::Paused`.
//!
//! Capturing full VM and per-vCPU KVM state in Stage 2 of the pause protocol ensures that
//! `PausedGuest` holds a deterministic, read-only snapshot source without performing extra
//! ioctls on inspection or export.

use std::collections::BTreeMap;

use kvm_bindings::{
    KVM_IRQCHIP_IOAPIC, KVM_IRQCHIP_PIC_MASTER, KVM_IRQCHIP_PIC_SLAVE, Msrs, kvm_clock_data,
    kvm_debugregs, kvm_irqchip, kvm_lapic_state, kvm_mp_state, kvm_msr_entry, kvm_pit_state2,
    kvm_regs, kvm_sregs, kvm_vcpu_events, kvm_xcrs, kvm_xsave,
};
use primitive::VcpuId;

use crate::kvm::error::KvmError;
use crate::kvm::vcpu::KvmVcpu;
use crate::kvm::vm::KvmVm;

/// `KVM_PIT_FLAGS_HPET_LEGACY` (`linux/arch/x86/include/uapi/asm/kvm.h`).
///
/// Transitioning this bit `0 -> 1` in `KVM_SET_PIT2` triggers `destroy_pit_timer` (cancelling the
/// background `hrtimer` and flushing `kvm-pit/<pid>`) while preserving `channels[0].mode`
/// (`linux/arch/x86/kvm/i8254.c`).
pub(crate) const KVM_PIT_FLAGS_HPET_LEGACY: u32 = 1;

const CORE_SNAPSHOT_MSRS: &[u32] = &[
    0x0000_0010, // MSR_IA32_TSC
    0x0000_06e0, // MSR_IA32_TSC_DEADLINE
    0x4b56_4d00, // MSR_KVM_WALL_CLOCK_NEW
    0x4b56_4d01, // MSR_KVM_SYSTEM_TIME_NEW
];

/// VM-level KVM state captured once all vCPUs are parked and the PIT timer is quiesced.
#[derive(Clone)]
pub(crate) struct FrozenVmState {
    pub(crate) clock: kvm_clock_data,
    pub(crate) pit2: kvm_pit_state2,
    #[allow(dead_code, reason = "consumed by snapshot export once snapshot/ lands")]
    pub(crate) pic_master: kvm_irqchip,
    #[allow(dead_code, reason = "consumed by snapshot export once snapshot/ lands")]
    pub(crate) pic_slave: kvm_irqchip,
    #[allow(dead_code, reason = "consumed by snapshot export once snapshot/ lands")]
    pub(crate) ioapic: kvm_irqchip,
}

impl FrozenVmState {
    /// Captures VM clock, quiesces the background `kvm-pit` worker before reading interrupt
    /// controllers, and snapshots both PICs and the IOAPIC.
    pub(crate) fn capture_and_quiesce_pit(vm: &KvmVm) -> Result<Self, KvmError> {
        let clock = vm.clock()?;
        let pit2 = vm.pit2()?;

        if pit2.flags & KVM_PIT_FLAGS_HPET_LEGACY == 0 {
            let mut disarmed = pit2;
            disarmed.flags |= KVM_PIT_FLAGS_HPET_LEGACY;
            vm.set_pit2(&disarmed)?;
        }

        let pic_master = vm.irqchip(KVM_IRQCHIP_PIC_MASTER)?;
        let pic_slave = vm.irqchip(KVM_IRQCHIP_PIC_SLAVE)?;
        let ioapic = vm.irqchip(KVM_IRQCHIP_IOAPIC)?;

        Ok(Self {
            clock,
            pit2,
            pic_master,
            pic_slave,
            ioapic,
        })
    }

    /// Restores VM-level timers when transitioning `Paused -> Running`.
    ///
    /// Always writes back `self.pit2` so any temporary `KVM_PIT_FLAGS_HPET_LEGACY` bit set during
    /// pause is cleared (even before the first instruction runs) and any periodic PIT reinject
    /// counter is reset to zero. Restores the frozen `kvmclock` (clearing `KVM_CLOCK_REALTIME`)
    /// when resuming a guest that has already run.
    pub(crate) fn restore_for_resume(
        &self,
        vm: &KvmVm,
        has_ever_run: bool,
    ) -> Result<(), KvmError> {
        vm.set_pit2(&self.pit2)?;
        if has_ever_run {
            let frozen_clock = kvm_clock_data {
                clock: self.clock.clock,
                flags: 0,
                ..Default::default()
            };
            vm.set_clock(&frozen_clock)?;
        }
        Ok(())
    }
}

/// Per-vCPU KVM state captured locally on the parked vCPU thread in kernel-safe order.
pub(crate) struct FrozenVcpuState {
    pub(crate) mp_state: kvm_mp_state,
    pub(crate) regs: kvm_regs,
    #[allow(dead_code, reason = "consumed by snapshot export once snapshot/ lands")]
    pub(crate) sregs: kvm_sregs,
    #[allow(dead_code, reason = "consumed by snapshot export once snapshot/ lands")]
    pub(crate) xsave: kvm_xsave,
    #[allow(dead_code, reason = "consumed by snapshot export once snapshot/ lands")]
    pub(crate) xcrs: kvm_xcrs,
    #[allow(dead_code, reason = "consumed by snapshot export once snapshot/ lands")]
    pub(crate) debug_regs: kvm_debugregs,
    #[allow(dead_code, reason = "consumed by snapshot export once snapshot/ lands")]
    pub(crate) lapic: kvm_lapic_state,
    #[allow(dead_code, reason = "consumed by snapshot export once snapshot/ lands")]
    pub(crate) msrs: Vec<(u32, u64)>,
    #[allow(dead_code, reason = "consumed by snapshot export once snapshot/ lands")]
    pub(crate) vcpu_events: kvm_vcpu_events,
}

impl Clone for FrozenVcpuState {
    fn clone(&self) -> Self {
        Self {
            mp_state: self.mp_state,
            regs: self.regs,
            sregs: self.sregs,
            xsave: kvm_xsave {
                region: self.xsave.region,
                ..Default::default()
            },
            xcrs: self.xcrs,
            debug_regs: self.debug_regs,
            lapic: self.lapic,
            msrs: self.msrs.clone(),
            vcpu_events: self.vcpu_events,
        }
    }
}

impl FrozenVcpuState {
    /// Captures per-vCPU KVM state on the owning vCPU thread.
    ///
    /// Ordering invariants (`linux/arch/x86/kvm/x86.c`):
    /// 1. `KVM_GET_MP_STATE` MUST run first because it invokes `kvm_apic_accept_events`, which
    ///    processes pending `INIT`/`SIPI` and may update `CS:RIP` and `mp_state`.
    /// 2. `KVM_GET_VCPU_EVENTS` runs last after `MP_STATE` and `LAPIC` (`sync_pir_to_irr`) have
    ///    settled pending architectural events.
    pub(crate) fn capture(vcpu: &KvmVcpu) -> Result<Self, KvmError> {
        let mp_state = vcpu.mp_state()?;
        let regs = vcpu.regs()?;
        let sregs = vcpu.sregs()?;
        let xsave = vcpu.xsave()?;
        let xcrs = vcpu.xcrs()?;
        let debug_regs = vcpu.debug_regs()?;
        let lapic = vcpu.lapic()?;

        let mut msrs = Vec::with_capacity(CORE_SNAPSHOT_MSRS.len());
        for &index in CORE_SNAPSHOT_MSRS {
            let entry = kvm_msr_entry {
                index,
                ..Default::default()
            };
            let mut single = Msrs::from_entries(&[entry]).expect("single MSR entry fits");
            if let Ok(1) = vcpu.msrs(&mut single) {
                let value = single.as_slice()[0].data;
                msrs.push((index, value));
            }
        }

        let vcpu_events = vcpu.vcpu_events()?;

        Ok(Self {
            mp_state,
            regs,
            sregs,
            xsave,
            xcrs,
            debug_regs,
            lapic,
            msrs,
            vcpu_events,
        })
    }
}

/// Complete immutable KVM snapshot held by `PausedGuest`.
#[derive(Clone)]
pub(crate) struct FrozenKvmState {
    pub(crate) vm: FrozenVmState,
    #[allow(
        dead_code,
        reason = "captured on pause for verification and future snapshot export"
    )]
    pub(crate) vcpus: BTreeMap<VcpuId, FrozenVcpuState>,
}
