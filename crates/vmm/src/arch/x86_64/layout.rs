//! x86-64 guest physical address layout constants.

use primitive::Gpa;

/// 1-page identity map address required by KVM before creating vCPUs; must be below `KVM_TSS_START`.
pub(crate) const KVM_IDENTITY_MAP_START: Gpa = Gpa::new(0xfffb_c000);
pub(crate) const KVM_IDENTITY_MAP_SIZE: u64 = 0x1000;

/// 3-page Task State Segment address required by KVM on Intel VT-x for real-mode execution.
pub(crate) const KVM_TSS_START: Gpa = Gpa::new(0xfffb_d000);
pub(crate) const KVM_TSS_SIZE: u64 = 0x3000;

/// Start of the 32-bit PCI/MMIO/APIC hole (3 GiB).
pub(crate) const MMIO32_HOLE_START: Gpa = Gpa::new(0xc000_0000);
/// Start of high guest RAM above the 4 GiB boundary.
pub(crate) const HIGH_RAM_START: Gpa = Gpa::new(0x1_0000_0000);

/// PVH `hvm_start_info` structure GPA (56 bytes, passed to BSP in `EBX`).
pub(crate) const HVM_START_INFO_GPA: Gpa = Gpa::new(0x6000);
/// PVH `hvm_modlist_entry` array GPA (for optional initrd).
pub(crate) const HVM_MODLIST_GPA: Gpa = Gpa::new(0x6040);
/// PVH `hvm_memmap_table_entry` (E820) array GPA.
pub(crate) const HVM_MEMMAP_GPA: Gpa = Gpa::new(0x7000);
/// Kernel command line GPA and maximum length (64 KiB).
pub(crate) const CMDLINE_GPA: Gpa = Gpa::new(0x2_0000);
pub(crate) const CMDLINE_MAX_SIZE: usize = 0x1_0000;

/// Start of the reserved low-memory EBDA/BIOS window (`[0x9fc00, 0x100000)`).
pub(crate) const EBDA_RESERVED_START: Gpa = Gpa::new(0x9_fc00);
/// Intel MP 1.4 Floating Pointer and Configuration Table location inside the 64 KiB BIOS ROM scan
/// range (`linux/arch/x86/kernel/mpparse.c` `default_find_smp_config`).
pub(crate) const MPTABLE_START_GPA: Gpa = Gpa::new(0xf_0000);
pub(crate) const MPTABLE_MAX_SIZE: usize = 0x1_0000;
/// End of the 1 MiB low BIOS/ISA reserved window.
pub(crate) const LOW_BIOS_END: Gpa = Gpa::new(0x10_0000);

/// Default x86 IOAPIC MMIO base address.
pub(crate) const IOAPIC_PHYS_BASE: u32 = 0xfec0_0000;
/// Default x86 Local APIC MMIO base address.
pub(crate) const LAPIC_PHYS_BASE: u32 = 0xfee0_0000;
