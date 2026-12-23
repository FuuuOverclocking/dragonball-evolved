use primitive::Gpa;

/// Start of the initial 32-bit protected-mode boot GDT in low guest RAM.
pub(crate) const BOOT_GDT_START: Gpa = Gpa::new(0x500);

/// Start of the null boot IDT in low guest RAM.
pub(crate) const BOOT_IDT_START: Gpa = Gpa::new(0x520);

/// Start of the PVH `hvm_start_info` structure in low guest RAM.
pub(crate) const PVH_INFO_START: Gpa = Gpa::new(0x6000);

/// Start of the PVH `hvm_modlist_entry` that describes the initial ramdisk, in low guest RAM.
pub(crate) const MODLIST_START: Gpa = Gpa::new(0x6800);

/// Start of the PVH `hvm_memmap_table_entry` array in low guest RAM.
pub(crate) const MEMMAP_START: Gpa = Gpa::new(0x7000);

/// Start of the NUL-terminated guest kernel command line buffer in low guest RAM.
pub(crate) const CMDLINE_START: Gpa = Gpa::new(0x2_0000);

/// Maximum byte capacity of the guest kernel command line buffer (64 KiB).
pub(crate) const CMDLINE_MAX_SIZE: usize = 0x1_0000;

/// Start of the EBDA / legacy BIOS boot area reserved in the guest memory map.
pub(crate) const EBDA_START: Gpa = Gpa::new(0x9_fc00);

/// Start of the ACPI SDT area, equal to `EBDA_START` inside the reserved PVH memmap window.
pub(crate) const ACPI_TABLES_START: Gpa = Gpa::new(0x9_fc00);

/// Start of the ACPI RSDP inside the BIOS scan window, also marking the end of the SDT area.
pub(crate) const RSDP_START: Gpa = Gpa::new(0xe_0000);

/// Start of high guest RAM above the 1 MiB legacy BIOS window.
pub(crate) const HIGH_MEM_START: Gpa = Gpa::new(0x10_0000);

/// Start of the 32-bit PCI / MMIO / APIC device hole (3 GiB).
pub(crate) const MMIO32_START: Gpa = Gpa::new(0xc000_0000);

/// Start of the window from which the guest assigns addresses to PCI BARs.
pub(crate) const PCI_MMIO32_START: Gpa = MMIO32_START;

/// Size of the PCI BAR window (512 MiB).
pub(crate) const PCI_MMIO32_SIZE: u64 = 512 << 20;

/// Start of the PCI ECAM window. Without SMBIOS tables Linux accepts one only below 4 GiB.
pub(crate) const PCI_ECAM_START: Gpa = Gpa::new(0xe000_0000);

/// Size reserved for the PCI ECAM window (256 MiB), enough for all 256 buses. The ACPI tables
/// declare only the buses there are.
pub(crate) const PCI_ECAM_SIZE: u64 = 256 << 20;

/// Guest physical base address of the in-kernel IOAPIC MMIO registers.
pub(crate) const IOAPIC_START: Gpa = Gpa::new(0xfec0_0000);

/// Guest physical base address of the in-kernel Local APIC MMIO registers.
pub(crate) const LAPIC_START: Gpa = Gpa::new(0xfee0_0000);

/// 1-page identity map address required by KVM before creating vCPUs; must be below `KVM_TSS_START`.
pub(crate) const KVM_IDENTITY_MAP_START: Gpa = Gpa::new(0xfffb_c000);

/// Size of the KVM identity map reservation (1 x86 page, 4 KiB).
pub(crate) const KVM_IDENTITY_MAP_SIZE: u64 = 0x1000;

/// 3-page Task State Segment address required by KVM on Intel VT-x for real-mode execution.
pub(crate) const KVM_TSS_START: Gpa = Gpa::new(0xfffb_d000);

/// Size of the KVM TSS reservation (3 x86 pages, 12 KiB).
pub(crate) const KVM_TSS_SIZE: u64 = 0x3000;

/// Start of 64-bit guest RAM above the 32-bit MMIO hole (4 GiB).
pub(crate) const RAM_64BIT_START: Gpa = Gpa::new(1 << 32);

/// Start of the AMD HyperTransport reserved hole (1012 GiB), used as the upper RAM bound.
pub(crate) const AMD_HT_HOLE_START: Gpa = Gpa::new(0xfd_0000_0000);
