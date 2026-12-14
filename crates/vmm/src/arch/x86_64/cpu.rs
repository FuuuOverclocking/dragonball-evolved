//! Pure x86_64 vCPU boot state builders for Xen PVH guests and thin boot-memory writers.
//!
//! Register, GDT, and segment encodings follow the Xen PVH 32-bit protected-mode entry ABI
//! (`PE | ET`, flat 4 GiB code/data segments, paging and long mode disabled).

use std::mem::size_of_val;

use kvm_bindings::{
    kvm_cpuid_entry2, kvm_fpu, kvm_lapic_state, kvm_msr_entry, kvm_regs, kvm_segment, kvm_sregs,
};
use primitive::VcpuId;
use vm_memory::{Bytes, GuestAddress, GuestMemoryBackend, GuestMemoryError};

use crate::arch::x86_64::layout::{BOOT_GDT_START, BOOT_IDT_START};
use crate::arch::x86_64::pvh::PvhBoot;

/// CR0 bit 0: Protected Mode Enable.
const X86_CR0_PE: u64 = 0x1;

/// CR0 bit 4: Extension Type (hardwired to 1 on modern x86 CPUs).
const X86_CR0_ET: u64 = 0x10;

/// CPUID.01H:ECX bit 31: running under a hypervisor.
const CPUID_ECX_HYPERVISOR: u32 = 1 << 31;

/// Architectural x86 MSR index: Time Stamp Counter (`MSR_IA32_TSC`).
const MSR_IA32_TSC: u32 = 0x10;
/// Architectural x86 MSR index: SYSENTER CS (`MSR_IA32_SYSENTER_CS`).
const MSR_IA32_SYSENTER_CS: u32 = 0x174;
/// Architectural x86 MSR index: SYSENTER ESP (`MSR_IA32_SYSENTER_ESP`).
const MSR_IA32_SYSENTER_ESP: u32 = 0x175;
/// Architectural x86 MSR index: SYSENTER EIP (`MSR_IA32_SYSENTER_EIP`).
const MSR_IA32_SYSENTER_EIP: u32 = 0x176;
/// Architectural x86 MSR index: Miscellaneous Enable (`MSR_IA32_MISC_ENABLE`).
const MSR_IA32_MISC_ENABLE: u32 = 0x1a0;
/// `MSR_IA32_MISC_ENABLE` bit 0: enable fast-string operations.
const MSR_IA32_MISC_ENABLE_FAST_STRING: u64 = 0x1;
/// Architectural x86 MSR index: MTRR default memory type (`MSR_MTRRdefType`).
const MSR_MTRR_DEF_TYPE: u32 = 0x2ff;
/// `MSR_MTRRdefType` value: MTRR enabled (bit 11) with Write-Back default type (`0x6`).
const MSR_MTRR_DEF_TYPE_WRITE_BACK: u64 = (1 << 11) | 0x6;
/// Architectural x86_64 MSR index: legacy SYSCALL target (`MSR_STAR`).
const MSR_STAR: u32 = 0xc000_0081;
/// Architectural x86_64 MSR index: 64-bit SYSCALL target (`MSR_LSTAR`).
const MSR_LSTAR: u32 = 0xc000_0082;
/// Architectural x86_64 MSR index: compatibility-mode SYSCALL target (`MSR_CSTAR`).
const MSR_CSTAR: u32 = 0xc000_0083;
/// Architectural x86_64 MSR index: SYSCALL RFLAGS mask (`MSR_SYSCALL_MASK`).
const MSR_SYSCALL_MASK: u32 = 0xc000_0084;
/// Architectural x86_64 MSR index: SWAPGS target GS base (`MSR_KERNEL_GS_BASE`).
const MSR_KERNEL_GS_BASE: u32 = 0xc000_0102;

/// Local APIC register byte offset for LVT LINT0 (`APIC_LVT0`).
const APIC_LVT0_OFFSET: usize = 0x350;
/// Local APIC register byte offset for LVT LINT1 (`APIC_LVT1`).
const APIC_LVT1_OFFSET: usize = 0x360;
/// Local APIC LVT delivery mode field mask (bits 10:8).
const APIC_DELIVERY_MODE_MASK: u32 = 0x700;
/// Local APIC LVT delivery mode: Non-Maskable Interrupt (`0b100`).
const APIC_DELIVERY_MODE_NMI: u32 = 0b100;
/// Local APIC LVT delivery mode: External Interrupt (`0b111`).
const APIC_DELIVERY_MODE_EXTINT: u32 = 0b111;

/// Encodes an x86 segment descriptor entry from architectural flags, base, and 20-bit limit.
pub(crate) const fn gdt_entry(flags: u16, base: u32, limit: u32) -> u64 {
    let base = base as u64;
    let flags = flags as u64;
    let limit = limit as u64;
    ((base & 0xff00_0000) << (56 - 24))
        | ((flags & 0x0000_f0ff) << 40)
        | ((limit & 0x000f_0000) << (48 - 16))
        | ((base & 0x00ff_ffff) << 16)
        | (limit & 0x0000_ffff)
}

/// Boot GDT for 32-bit flat protected-mode PVH entry: null, code, data, and 32-bit busy TSS.
pub(crate) const BOOT_GDT: [u64; 4] = [
    gdt_entry(0, 0, 0),                // 0: NULL
    gdt_entry(0xc09b, 0, 0xffff_ffff), // 1: 32-bit flat CODE
    gdt_entry(0xc093, 0, 0xffff_ffff), // 2: 32-bit flat DATA
    gdt_entry(0x008b, 0, 0x67),        // 3: 32-bit busy TSS
];

/// Decodes a raw GDT descriptor and table index into a `kvm_segment` for `KVM_SET_SREGS`.
///
/// When the granularity flag (`G`) is set, scales the 20-bit descriptor limit to the full 32-bit
/// byte limit expected by VMCS/KVM in 32-bit protected mode.
pub(crate) fn segment_from_gdt(entry: u64, index: u8) -> kvm_segment {
    let base = ((entry & 0xff00_0000_0000_0000) >> 32)
        | ((entry & 0x0000_00ff_0000_0000) >> 16)
        | ((entry & 0x0000_0000_ffff_0000) >> 16);
    let g = ((entry & 0x0080_0000_0000_0000) >> 55) as u8;
    let raw_limit =
        (((entry & 0x000f_0000_0000_0000) >> 32) | (entry & 0x0000_0000_0000_ffff)) as u32;
    let limit = if g == 0 {
        raw_limit
    } else {
        (raw_limit << 12) | 0xfff
    };
    let present = ((entry & 0x0000_8000_0000_0000) >> 47) as u8;

    kvm_segment {
        base,
        limit,
        selector: u16::from(index) * 8,
        type_: ((entry & 0x0000_0f00_0000_0000) >> 40) as u8,
        present,
        dpl: ((entry & 0x0000_6000_0000_0000) >> 45) as u8,
        db: ((entry & 0x0040_0000_0000_0000) >> 54) as u8,
        s: ((entry & 0x0000_1000_0000_0000) >> 44) as u8,
        l: ((entry & 0x0020_0000_0000_0000) >> 53) as u8,
        g,
        avl: ((entry & 0x0010_0000_0000_0000) >> 52) as u8,
        unusable: u8::from(present == 0),
        padding: 0,
    }
}

/// Encodes a GDT descriptor slice in little-endian byte order.
pub(crate) fn encode_gdt(table: &[u64]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(size_of_val(table));
    for &entry in table {
        bytes.extend_from_slice(&entry.to_le_bytes());
    }
    bytes
}

/// Transforms KVM's default `kvm_sregs` into the PVH 32-bit protected-mode boot state.
///
/// Preserves KVM-initialized fields such as `apic_base` while setting flat 32-bit code/data
/// segments, the busy TSS descriptor, GDTR/IDTR pointing at `BOOT_GDT_START`/`BOOT_IDT_START`,
/// `CR0 = PE | ET`, `CR4 = 0`, and `EFER = 0`.
pub(crate) fn pvh_sregs(mut sregs: kvm_sregs) -> kvm_sregs {
    let code = segment_from_gdt(BOOT_GDT[1], 1);
    let data = segment_from_gdt(BOOT_GDT[2], 2);
    let tss = segment_from_gdt(BOOT_GDT[3], 3);

    sregs.cs = code;
    sregs.ds = data;
    sregs.es = data;
    sregs.fs = data;
    sregs.gs = data;
    sregs.ss = data;
    sregs.tr = tss;

    sregs.gdt.base = BOOT_GDT_START.raw();
    sregs.gdt.limit =
        u16::try_from(size_of_val(&BOOT_GDT) - 1).expect("boot GDT limit fits in u16");
    sregs.idt.base = BOOT_IDT_START.raw();
    sregs.idt.limit = 7;

    sregs.cr0 = X86_CR0_PE | X86_CR0_ET;
    sregs.cr4 = 0;
    sregs.efer = 0;
    sregs
}

/// Builds initial general-purpose registers for PVH BSP entry.
pub(crate) fn pvh_regs(boot: PvhBoot) -> kvm_regs {
    kvm_regs {
        rip: boot.entry.raw(),
        rbx: boot.start_info.raw(),
        // Bit 1 of RFLAGS is architecturally reserved as 1.
        rflags: 0x2,
        ..Default::default()
    }
}

/// Builds architectural power-on defaults for the x87 FPU and MXCSR state.
pub(crate) fn boot_fpu() -> kvm_fpu {
    kvm_fpu {
        fcw: 0x37f,
        mxcsr: 0x1f80,
        ..Default::default()
    }
}

/// Writes the PVH boot GDT and null IDT into guest memory during single-threaded boot setup.
pub(crate) fn write_boot_gdt<M: GuestMemoryBackend>(mem: &M) -> Result<(), GuestMemoryError> {
    mem.write_slice(&encode_gdt(&BOOT_GDT), GuestAddress(BOOT_GDT_START.raw()))?;
    mem.write_slice(&[0u8; 8], GuestAddress(BOOT_IDT_START.raw()))?;
    Ok(())
}

/// Applies per-vCPU topology and hypervisor fields onto a KVM-supported CPUID table.
///
/// Only the minimum fields required for booting (leaf `0x1` APIC ID, logical CPU count, and
/// hypervisor bit; leaves `0xb` and `0x1f` x2APIC ID across all subleaves) are modified here.
/// Full CPU model normalization and feature filtering will be layered on later.
pub(crate) fn patch_cpuid(entries: &mut [kvm_cpuid_entry2], vcpu: VcpuId, vcpu_count: u32) {
    let apic_id = vcpu.raw();
    for entry in entries {
        match entry.function {
            0x1 => {
                entry.ebx = (entry.ebx & 0x0000_ffff)
                    | ((apic_id & 0xff) << 24)
                    | ((vcpu_count & 0xff) << 16);
                entry.ecx |= CPUID_ECX_HYPERVISOR;
            }
            0xb | 0x1f => {
                entry.edx = apic_id;
            }
            _ => {}
        }
    }
}

/// Builds the initial x86_64 boot MSR entries required before entering a Linux guest.
pub(crate) fn boot_msrs() -> Vec<kvm_msr_entry> {
    let zero_msr = |index| kvm_msr_entry {
        index,
        data: 0,
        ..Default::default()
    };

    vec![
        zero_msr(MSR_IA32_SYSENTER_CS),
        zero_msr(MSR_IA32_SYSENTER_ESP),
        zero_msr(MSR_IA32_SYSENTER_EIP),
        zero_msr(MSR_STAR),
        zero_msr(MSR_CSTAR),
        zero_msr(MSR_KERNEL_GS_BASE),
        zero_msr(MSR_SYSCALL_MASK),
        zero_msr(MSR_LSTAR),
        zero_msr(MSR_IA32_TSC),
        kvm_msr_entry {
            index: MSR_IA32_MISC_ENABLE,
            data: MSR_IA32_MISC_ENABLE_FAST_STRING,
            ..Default::default()
        },
        kvm_msr_entry {
            index: MSR_MTRR_DEF_TYPE,
            data: MSR_MTRR_DEF_TYPE_WRITE_BACK,
            ..Default::default()
        },
    ]
}

fn read_lapic_reg(lapic: &kvm_lapic_state, offset: usize) -> u32 {
    let bytes = [
        lapic.regs[offset] as u8,
        lapic.regs[offset + 1] as u8,
        lapic.regs[offset + 2] as u8,
        lapic.regs[offset + 3] as u8,
    ];
    u32::from_le_bytes(bytes)
}

fn write_lapic_reg(lapic: &mut kvm_lapic_state, offset: usize, value: u32) {
    let bytes = value.to_le_bytes();
    lapic.regs[offset] = bytes[0] as i8;
    lapic.regs[offset + 1] = bytes[1] as i8;
    lapic.regs[offset + 2] = bytes[2] as i8;
    lapic.regs[offset + 3] = bytes[3] as i8;
}

fn with_delivery_mode(reg: u32, mode: u32) -> u32 {
    (reg & !APIC_DELIVERY_MODE_MASK) | ((mode & 0x7) << 8)
}

/// Sets LAPIC LVT0 (`0x350`) delivery mode to ExtINT and LVT1 (`0x360`) to NMI.
///
/// All other bits of both LVT registers and all other LAPIC registers are preserved.
pub(crate) fn set_lint_delivery_modes(lapic: &mut kvm_lapic_state) {
    let lvt0 = read_lapic_reg(lapic, APIC_LVT0_OFFSET);
    write_lapic_reg(
        lapic,
        APIC_LVT0_OFFSET,
        with_delivery_mode(lvt0, APIC_DELIVERY_MODE_EXTINT),
    );
    let lvt1 = read_lapic_reg(lapic, APIC_LVT1_OFFSET);
    write_lapic_reg(
        lapic,
        APIC_LVT1_OFFSET,
        with_delivery_mode(lvt1, APIC_DELIVERY_MODE_NMI),
    );
}

#[cfg(test)]
mod tests {
    use kvm_bindings::{kvm_cpuid_entry2, kvm_lapic_state, kvm_sregs};
    use primitive::VcpuId;

    use super::{
        APIC_LVT0_OFFSET, APIC_LVT1_OFFSET, BOOT_GDT, CPUID_ECX_HYPERVISOR, MSR_IA32_MISC_ENABLE,
        MSR_IA32_MISC_ENABLE_FAST_STRING, MSR_MTRR_DEF_TYPE, MSR_MTRR_DEF_TYPE_WRITE_BACK,
        X86_CR0_ET, X86_CR0_PE, boot_fpu, boot_msrs, encode_gdt, patch_cpuid, pvh_regs, pvh_sregs,
        read_lapic_reg, segment_from_gdt, set_lint_delivery_modes, write_lapic_reg,
    };
    use crate::arch::x86_64::layout::{BOOT_GDT_START, BOOT_IDT_START, PVH_INFO_START};
    use crate::arch::x86_64::pvh::PvhBoot;

    #[test]
    fn boot_gdt_entries_match_pvh_descriptors() {
        assert_eq!(BOOT_GDT[0], 0);
        assert_eq!(BOOT_GDT[1], 0x00cf_9b00_0000_ffff);
        assert_eq!(BOOT_GDT[2], 0x00cf_9300_0000_ffff);
        assert_eq!(BOOT_GDT[3], 0x0000_8b00_0000_0067);

        let encoded = encode_gdt(&BOOT_GDT);
        assert_eq!(encoded.len(), 32);
        assert_eq!(
            u64::from_le_bytes(encoded[8..16].try_into().unwrap()),
            BOOT_GDT[1]
        );
    }

    #[test]
    fn segment_from_gdt_decodes_pvh_code_and_tss() {
        let code = segment_from_gdt(BOOT_GDT[1], 1);
        assert_eq!(code.base, 0);
        assert_eq!(code.limit, 0xffff_ffff);
        assert_eq!(code.selector, 0x8);
        assert_eq!(code.type_, 0xb);
        assert_eq!(code.present, 1);
        assert_eq!(code.dpl, 0);
        assert_eq!(code.db, 1);
        assert_eq!(code.s, 1);
        assert_eq!(code.l, 0);
        assert_eq!(code.g, 1);
        assert_eq!(code.avl, 0);
        assert_eq!(code.unusable, 0);

        let tss = segment_from_gdt(BOOT_GDT[3], 3);
        assert_eq!(tss.base, 0);
        assert_eq!(tss.limit, 0x67);
        assert_eq!(tss.selector, 0x18);
        assert_eq!(tss.type_, 0xb);
        assert_eq!(tss.present, 1);
        assert_eq!(tss.s, 0);
        assert_eq!(tss.g, 0);
        assert_eq!(tss.unusable, 0);
    }

    #[test]
    fn pvh_sregs_sets_protected_mode_and_preserves_apic_base() {
        let initial = kvm_sregs {
            apic_base: 0xfee0_0900,
            cr4: 0x20,
            efer: 0x500,
            ..Default::default()
        };
        let sregs = pvh_sregs(initial);

        assert_eq!(sregs.apic_base, 0xfee0_0900);
        assert_eq!(sregs.cr0, X86_CR0_PE | X86_CR0_ET);
        assert_eq!(sregs.cr4, 0);
        assert_eq!(sregs.efer, 0);
        assert_eq!(sregs.cs.selector, 0x8);
        assert_eq!(sregs.ds.selector, 0x10);
        assert_eq!(sregs.es.selector, 0x10);
        assert_eq!(sregs.fs.selector, 0x10);
        assert_eq!(sregs.gs.selector, 0x10);
        assert_eq!(sregs.ss.selector, 0x10);
        assert_eq!(sregs.tr.selector, 0x18);
        assert_eq!(sregs.gdt.base, BOOT_GDT_START.raw());
        assert_eq!(sregs.gdt.limit, 31);
        assert_eq!(sregs.idt.base, BOOT_IDT_START.raw());
        assert_eq!(sregs.idt.limit, 7);
    }

    #[test]
    fn pvh_regs_and_boot_fpu_match_pvh_abi() {
        let regs = pvh_regs(PvhBoot {
            entry: 0x0100_0000.into(),
            start_info: PVH_INFO_START,
        });
        assert_eq!(regs.rip, 0x0100_0000);
        assert_eq!(regs.rbx, PVH_INFO_START.raw());
        assert_eq!(regs.rflags, 0x2);
        assert_eq!(regs.rax, 0);
        assert_eq!(regs.rsp, 0);

        let fpu = boot_fpu();
        assert_eq!(fpu.fcw, 0x37f);
        assert_eq!(fpu.mxcsr, 0x1f80);
    }

    #[test]
    fn patch_cpuid_updates_topology_and_hypervisor_only() {
        let mut entries = [
            kvm_cpuid_entry2 {
                function: 0x0,
                eax: 0x1f,
                ebx: 0x756e_6547,
                ..Default::default()
            },
            kvm_cpuid_entry2 {
                function: 0x1,
                ebx: 0xffaa_0801,
                ecx: 0x0000_0201,
                ..Default::default()
            },
            kvm_cpuid_entry2 {
                function: 0xb,
                index: 0,
                edx: 0xdead_beef,
                ..Default::default()
            },
            kvm_cpuid_entry2 {
                function: 0xb,
                index: 1,
                edx: 0xdead_beef,
                ..Default::default()
            },
            kvm_cpuid_entry2 {
                function: 0x1f,
                index: 0,
                edx: 0xcafe_babe,
                ..Default::default()
            },
            kvm_cpuid_entry2 {
                function: 0x8000_0001,
                edx: 0x2010_0800,
                ..Default::default()
            },
        ];

        patch_cpuid(&mut entries, VcpuId::new(3), 4);

        // Unrelated leaves remain untouched.
        assert_eq!(entries[0].eax, 0x1f);
        assert_eq!(entries[0].ebx, 0x756e_6547);
        assert_eq!(entries[5].edx, 0x2010_0800);

        // Leaf 1 updates ebx[31:16] and ecx[31] while preserving lower ebx and other ecx bits.
        assert_eq!(entries[1].ebx, (3 << 24) | (4 << 16) | 0x0801);
        assert_eq!(entries[1].ecx, 0x0000_0201 | CPUID_ECX_HYPERVISOR);

        // All subleaves of 0xb and 0x1f get x2APIC ID in edx.
        assert_eq!(entries[2].edx, 3);
        assert_eq!(entries[3].edx, 3);
        assert_eq!(entries[4].edx, 3);
    }

    #[test]
    fn boot_msrs_include_fast_string_and_write_back_mtrr() {
        let msrs = boot_msrs();
        assert_eq!(msrs.len(), 11);

        let misc = msrs
            .iter()
            .find(|m| m.index == MSR_IA32_MISC_ENABLE)
            .expect("MSR_IA32_MISC_ENABLE present");
        assert_eq!(misc.data, MSR_IA32_MISC_ENABLE_FAST_STRING);

        let mtrr = msrs
            .iter()
            .find(|m| m.index == MSR_MTRR_DEF_TYPE)
            .expect("MSR_MTRRdefType present");
        assert_eq!(mtrr.data, MSR_MTRR_DEF_TYPE_WRITE_BACK);
        assert_eq!(mtrr.data, (1 << 11) | 6);
    }

    #[test]
    fn set_lint_delivery_modes_updates_only_bits_10_to_8() {
        let mut lapic = kvm_lapic_state::default();
        write_lapic_reg(&mut lapic, APIC_LVT0_OFFSET, 0x8001_0255);
        write_lapic_reg(&mut lapic, APIC_LVT1_OFFSET, 0x0001_07aa);
        write_lapic_reg(&mut lapic, 0x340, 0x1234_5678);

        set_lint_delivery_modes(&mut lapic);

        assert_eq!(read_lapic_reg(&lapic, APIC_LVT0_OFFSET), 0x8001_0755);
        assert_eq!(read_lapic_reg(&lapic, APIC_LVT1_OFFSET), 0x0001_04aa);
        assert_eq!(read_lapic_reg(&lapic, 0x340), 0x1234_5678);
    }
}
