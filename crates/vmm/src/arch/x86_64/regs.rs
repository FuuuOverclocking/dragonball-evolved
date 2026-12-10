//! Initial x86-64 PVH vCPU register, segment, FPU, LAPIC, and MSR configuration.

use kvm_bindings::{
    CpuId, KVM_MP_STATE_RUNNABLE, KVM_MP_STATE_UNINITIALIZED, Msrs, kvm_fpu, kvm_lapic_state,
    kvm_mp_state, kvm_msr_entry, kvm_regs, kvm_segment, kvm_sregs,
};
use primitive::{Gpa, VcpuId};

use crate::arch::x86_64::cpuid::filter_cpuid;
use crate::arch::x86_64::layout::HVM_START_INFO_GPA;
use crate::kvm::{KvmError, KvmVcpu};

const CR0_PE: u64 = 1;
const RFLAGS_RESERVED_BIT1: u64 = 1 << 1;

const LAPIC_REG_LVT0_OFFSET: usize = 0x350;
const LAPIC_REG_LVT1_OFFSET: usize = 0x360;
const LAPIC_LVT_DELIVERY_EXTINT: u32 = 0x0000_0700;
const LAPIC_LVT_DELIVERY_NMI: u32 = 0x0000_0400;
const LAPIC_LVT_MASKED: u32 = 0x0001_0000;

const MSR_IA32_MISC_ENABLE: u32 = 0x01a0;
const MSR_IA32_MISC_ENABLE_FAST_STRING: u64 = 1;

/// Configures a newly created x86-64 vCPU for PVH direct kernel boot.
///
/// - BSP (`VcpuId(0)`) starts in 32-bit flat protected mode (paging disabled) at `entry_gpa` with
///   `EBX = HVM_START_INFO_GPA`, `LVT0 = ExtINT`, `LVT1 = NMI`, and `KVM_MP_STATE_RUNNABLE`.
/// - APs (`VcpuId(1..)`) start in `KVM_MP_STATE_UNINITIALIZED` awaiting INIT-SIPI-SIPI from BSP.
pub(crate) fn configure_pvh_vcpu(
    vcpu: &KvmVcpu,
    supported_cpuid: CpuId,
    num_cpus: u8,
    entry_gpa: Gpa,
) -> Result<(), KvmError> {
    let id = vcpu.id();
    let tsc_khz = vcpu.tsc_khz().ok();
    let cpuid = filter_cpuid(supported_cpuid, id, num_cpus, tsc_khz);
    vcpu.set_cpuid2(&cpuid)?;

    let fpu = kvm_fpu {
        fcw: 0x037f,
        mxcsr: 0x1f80,
        ..Default::default()
    };
    vcpu.set_fpu(&fpu)?;

    let mut lapic = vcpu.lapic()?;
    if id == VcpuId::new(0) {
        write_lapic_reg(&mut lapic, LAPIC_REG_LVT0_OFFSET, LAPIC_LVT_DELIVERY_EXTINT);
    } else {
        write_lapic_reg(
            &mut lapic,
            LAPIC_REG_LVT0_OFFSET,
            LAPIC_LVT_DELIVERY_EXTINT | LAPIC_LVT_MASKED,
        );
    }
    write_lapic_reg(&mut lapic, LAPIC_REG_LVT1_OFFSET, LAPIC_LVT_DELIVERY_NMI);
    vcpu.set_lapic(&lapic)?;

    let misc_enable = kvm_msr_entry {
        index: MSR_IA32_MISC_ENABLE,
        data: MSR_IA32_MISC_ENABLE_FAST_STRING,
        ..Default::default()
    };
    let msrs = Msrs::from_entries(&[misc_enable]).expect("single MSR entry fits");
    vcpu.set_msrs(&msrs)?;

    if id == VcpuId::new(0) {
        let mut sregs = vcpu.sregs()?;
        setup_pvh_flat_sregs(&mut sregs);
        vcpu.set_sregs(&sregs)?;

        let regs = kvm_regs {
            rip: entry_gpa.raw(),
            rbx: HVM_START_INFO_GPA.raw(),
            rflags: RFLAGS_RESERVED_BIT1,
            ..Default::default()
        };
        vcpu.set_regs(&regs)?;
        vcpu.set_mp_state(kvm_mp_state {
            mp_state: KVM_MP_STATE_RUNNABLE,
        })?;
    } else {
        vcpu.set_mp_state(kvm_mp_state {
            mp_state: KVM_MP_STATE_UNINITIALIZED,
        })?;
    }

    Ok(())
}

fn setup_pvh_flat_sregs(sregs: &mut kvm_sregs) {
    let code_seg = kvm_segment {
        base: 0,
        limit: 0xffff_ffff,
        selector: 0x08,
        type_: 0x0b, // execute/read, accessed
        present: 1,
        dpl: 0,
        db: 1, // 32-bit
        s: 1,  // code/data
        l: 0,
        g: 1, // 4 KiB granularity
        avl: 0,
        unusable: 0,
        padding: 0,
    };
    let data_seg = kvm_segment {
        base: 0,
        limit: 0xffff_ffff,
        selector: 0x10,
        type_: 0x03, // read/write, accessed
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
    let tr_seg = kvm_segment {
        base: 0,
        limit: 0x0000_ffff,
        selector: 0x18,
        type_: 0x0b, // 32-bit busy TSS
        present: 1,
        dpl: 0,
        db: 0,
        s: 0,
        l: 0,
        g: 0,
        avl: 0,
        unusable: 0,
        padding: 0,
    };

    sregs.cs = code_seg;
    sregs.ds = data_seg;
    sregs.es = data_seg;
    sregs.fs = data_seg;
    sregs.gs = data_seg;
    sregs.ss = data_seg;
    sregs.tr = tr_seg;
    sregs.cr0 = CR0_PE;
    sregs.cr3 = 0;
    sregs.cr4 = 0;
    sregs.efer = 0;
}

fn write_lapic_reg(lapic: &mut kvm_lapic_state, offset: usize, value: u32) {
    let bytes = value.to_le_bytes();
    for (i, byte) in bytes.into_iter().enumerate() {
        lapic.regs[offset + i] = byte.cast_signed();
    }
}
