//! x86-64 guest memory planning (`crates/memory`) and PVH direct kernel loading (`linux-loader`).
//!
//! Follows the boot ordering documented in `docs/kvm-boot-ordering.md`:
//! - Phase 1-2 (`NoIrqchip`): construct `MemoryMap` + `HostMemory`, register all initial memslots.
//! - Phase 3 (`IrqchipReady`): create in-kernel IRQCHIP and PIT2.
//! - Phase 4 (non-KVM work hiding the SRCU grace period): load PVH ELF kernel, cmdline, optional
//!   initrd, Intel MP table, E820 table, and `hvm_start_info`.

use std::fs::{self, File};
use std::io;

use linux_loader::cmdline::Cmdline;
use linux_loader::configurator::pvh::PvhBootConfigurator;
use linux_loader::configurator::{BootConfigurator, BootParams};
use linux_loader::loader::elf::Elf as ElfLoader;
use linux_loader::loader::elf::start_info::{
    XEN_HVM_START_MAGIC_VALUE, hvm_memmap_table_entry, hvm_modlist_entry, hvm_start_info,
};
use linux_loader::loader::{KernelLoader, PvhBootCapability, load_cmdline};
use logger::info_unlimited;
use memory::{
    AdapterError, ArchReserveKind, BackingKind, BackingSpec, HostMemory, MapError, MemoryAccess,
    MemoryMap, RegionKind, RegionRecord, ShellError, boot_guest_memory, host_page_size,
    project_memslots,
};
use primitive::{BackingId, Gpa, GpaRange, MemslotId, RegionId};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

use crate::arch::x86_64::layout::{
    CMDLINE_GPA, CMDLINE_MAX_SIZE, EBDA_RESERVED_START, HIGH_RAM_START, HVM_MEMMAP_GPA,
    HVM_MODLIST_GPA, HVM_START_INFO_GPA, KVM_IDENTITY_MAP_SIZE, KVM_IDENTITY_MAP_START,
    KVM_TSS_SIZE, KVM_TSS_START, LOW_BIOS_END, MMIO32_HOLE_START, MPTABLE_START_GPA,
};
use crate::arch::x86_64::mptable::{MpTableError, encode_mptable};
use crate::decision::spec::{BootSourceSpec, ValidatedVmSpec};
use crate::kvm::{KvmError, KvmVm, MemslotFlags, NoIrqchip};

const E820_TYPE_RAM: u32 = 1;
const E820_TYPE_RESERVED: u32 = 2;

const MAX_STATIC_MEMSLOTS: u16 = 32;

/// Errors returned while constructing guest memory or loading a PVH kernel image.
#[derive(Debug, thiserror::Error)]
pub(crate) enum BootError {
    #[error("plan guest memory layout: {0}")]
    MemoryPlan(#[from] MapError),
    #[error("realize host memory backings: {0}")]
    HostMemory(#[from] ShellError),
    #[error("create boot guest-memory view: {0}")]
    BootAdapter(#[from] AdapterError),
    #[error("KVM memory setup failed: {0}")]
    Kvm(#[from] KvmError),
    #[error("open kernel image {path}: {source}")]
    OpenKernel {
        path: String,
        #[source]
        source: io::Error,
    },
    #[error("load ELF kernel image: {0}")]
    LoadElf(linux_loader::loader::Error),
    #[error("kernel ELF image does not expose a PVH 32-bit entry note (XEN_ELFNOTE_PHYS32_ENTRY)")]
    MissingPvhEntry,
    #[error("configure kernel command line: {0}")]
    Cmdline(String),
    #[error("read initrd image {path}: {source}")]
    ReadInitrd {
        path: String,
        #[source]
        source: io::Error,
    },
    #[error(
        "initrd of {size} bytes does not fit in low guest RAM after kernel end {kernel_end:#x}"
    )]
    InitrdOutOfBounds { size: u64, kernel_end: u64 },
    #[error("write boot structure ({what}) into guest memory: {detail}")]
    WriteGuestMemory { what: &'static str, detail: String },
    #[error("encode Intel MP table: {0}")]
    MpTable(#[from] MpTableError),
}

/// Pure x86-64 RAM layout derived from `total_ram_bytes`.
pub(crate) struct BuiltMemoryPlan {
    pub(crate) map: MemoryMap,
    pub(crate) gpa_limit: u64,
    pub(crate) low_ram_len: u64,
    pub(crate) high_ram_len: u64,
}

/// Builds a non-overlapping [`MemoryMap`] covering low RAM (`[0, min(total, 3 GiB))`), fixed
/// x86-64 architectural holes (`MMIO32`, `KVM_IDENTITY_MAP`, `KVM_TSS`), and optional high RAM
/// above 4 GiB.
pub(crate) fn build_memory_plan(total_ram_bytes: u64) -> Result<BuiltMemoryPlan, BootError> {
    let page = host_page_size();
    let low_ram_cap = MMIO32_HOLE_START.raw();
    let low_ram_len = total_ram_bytes.min(low_ram_cap);
    let high_ram_len = total_ram_bytes.saturating_sub(low_ram_cap);

    let mut map = MemoryMap::new();

    // Reserve architectural holes inside [3 GiB, 4 GiB) as pairwise-disjoint intervals.
    let mmio_before_id = GpaRange::from_start_len(
        MMIO32_HOLE_START,
        KVM_IDENTITY_MAP_START.raw() - low_ram_cap,
    )
    .expect("valid MMIO hole prefix");
    let id_range = GpaRange::from_start_len(KVM_IDENTITY_MAP_START, KVM_IDENTITY_MAP_SIZE)
        .expect("valid identity map range");
    let tss_range = GpaRange::from_start_len(KVM_TSS_START, KVM_TSS_SIZE).expect("valid TSS range");
    let tss_end = KVM_TSS_START.raw() + KVM_TSS_SIZE;
    let mmio_after_tss =
        GpaRange::from_start_len(Gpa::new(tss_end), HIGH_RAM_START.raw() - tss_end)
            .expect("valid MMIO hole suffix");

    map = map.reserve_arch(mmio_before_id, ArchReserveKind::Mmio32Hole)?;
    map = map.reserve_arch(id_range, ArchReserveKind::KvmIdentityMap)?;
    map = map.reserve_arch(tss_range, ArchReserveKind::KvmTss)?;
    map = map.reserve_arch(mmio_after_tss, ArchReserveKind::Mmio32Hole)?;

    let backing_id = BackingId::new(0);
    map = map.add_backing(
        backing_id,
        BackingSpec {
            size: total_ram_bytes,
            page_size: page,
            kind: BackingKind::SealedMemfd,
        },
    )?;

    let slot_pool = MemslotId::new(0)..=MemslotId::new(MAX_STATIC_MEMSLOTS - 1);

    let low_id = RegionId::new(0);
    let low_range = GpaRange::from_start_len(Gpa::new(0), low_ram_len)
        .expect("validated low RAM length is non-zero");
    map = map.add_region(
        low_range,
        RegionRecord {
            id: low_id,
            kind: RegionKind::Ram,
            backing: backing_id,
            backing_offset: 0,
            access: MemoryAccess::ReadWrite,
        },
    )?;
    let (next_map, _) = map.attach_region_slot(low_id, slot_pool.clone())?;
    map = next_map;

    if high_ram_len > 0 {
        let high_id = RegionId::new(1);
        let high_range = GpaRange::from_start_len(HIGH_RAM_START, high_ram_len)
            .expect("high RAM range does not overflow");
        map = map.add_region(
            high_range,
            RegionRecord {
                id: high_id,
                kind: RegionKind::Ram,
                backing: backing_id,
                backing_offset: low_ram_len,
                access: MemoryAccess::ReadWrite,
            },
        )?;
        let (next_map, _) = map.attach_region_slot(high_id, slot_pool)?;
        map = next_map;
    }

    let gpa_limit = HIGH_RAM_START.raw() + high_ram_len;

    Ok(BuiltMemoryPlan {
        map,
        gpa_limit,
        low_ram_len,
        high_ram_len,
    })
}

/// Realizes `HostMemory` and registers all projected initial memslots on `KvmVm<NoIrqchip>`
/// before `create_irqchip` (`docs/kvm-boot-ordering.md` Phase 2).
pub(crate) fn realize_and_register_memslots(
    vm: &KvmVm<NoIrqchip>,
    plan: &BuiltMemoryPlan,
) -> Result<HostMemory, BootError> {
    let mut host = HostMemory::new(plan.gpa_limit)?;
    host.realize(&plan.map)?;

    let slots = project_memslots(&plan.map);
    for (&slot, spec) in slots.iter() {
        let host_ptr = host
            .memslot_host_addr(spec)
            .expect("projected memslot was just realized in HostMemory");
        let flags = MemslotFlags {
            log_dirty_pages: false,
            read_only: spec.read_only,
        };
        // SAFETY: `host` is returned to the caller, stays mapped until after `vm` is dropped and
        // all vCPU threads have exited (`OwnedHostMemory::release(AllExited)`).
        unsafe { vm.set_memslot(slot, spec.range, host_ptr, flags) }?;
    }

    info_unlimited!(
        "Realized guest memory ({} MiB across {} KVM memslots)",
        (plan.low_ram_len + plan.high_ram_len) >> 20,
        slots.len()
    );

    Ok(host)
}

/// Loads the PVH ELF kernel, command line, optional initrd, Intel MP table, E820 table, and
/// `hvm_start_info` into `host`, returning the 32-bit PVH entry GPA.
pub(crate) fn load_pvh_kernel(
    host: &HostMemory,
    plan: &BuiltMemoryPlan,
    spec: &ValidatedVmSpec,
) -> Result<Gpa, BootError> {
    // SAFETY: Single-threaded boot load before any vCPU thread exists; `boot_mem` is dropped
    // before returning and `host` strictly outlives it.
    let boot_mem = unsafe { boot_guest_memory(host, &plan.map) }?;

    let entry = load_pvh_into_view(&boot_mem, plan, &spec.boot, spec.cpus)?;
    drop(boot_mem);
    Ok(entry)
}

fn load_pvh_into_view(
    boot_mem: &GuestMemoryMmap<()>,
    plan: &BuiltMemoryPlan,
    boot: &BootSourceSpec,
    cpus: u8,
) -> Result<Gpa, BootError> {
    let mut kernel_file = File::open(&boot.kernel).map_err(|source| BootError::OpenKernel {
        path: boot.kernel.display().to_string(),
        source,
    })?;
    let loaded =
        ElfLoader::load(boot_mem, None, &mut kernel_file, None).map_err(BootError::LoadElf)?;
    let entry_addr = match loaded.pvh_boot_cap {
        PvhBootCapability::PvhEntryPresent(addr) => Gpa::new(addr.0),
        PvhBootCapability::PvhEntryNotPresent | PvhBootCapability::PvhEntryIgnored => {
            return Err(BootError::MissingPvhEntry);
        }
    };

    // Load command line at CMDLINE_GPA.
    let mut cmdline =
        Cmdline::new(CMDLINE_MAX_SIZE).map_err(|err| BootError::Cmdline(err.to_string()))?;
    if let Some(raw_cmdline) = boot.cmdline.as_deref()
        && !raw_cmdline.is_empty()
    {
        cmdline
            .insert_str(raw_cmdline)
            .map_err(|err| BootError::Cmdline(err.to_string()))?;
    }
    load_cmdline(boot_mem, GuestAddress(CMDLINE_GPA.raw()), &cmdline)
        .map_err(|err| BootError::Cmdline(err.to_string()))?;

    // Write Intel MP 1.4 table into [0xf0000, 0x100000).
    let mptable_bytes = encode_mptable(cpus)?;
    boot_mem
        .write_slice(&mptable_bytes, GuestAddress(MPTABLE_START_GPA.raw()))
        .map_err(|err| BootError::WriteGuestMemory {
            what: "MP table",
            detail: err.to_string(),
        })?;

    // Optional initrd placed page-aligned after kernel_end within low RAM.
    let mut modlist: Option<hvm_modlist_entry> = None;
    if let Some(initrd_path) = &boot.initrd {
        let initrd_bytes = fs::read(initrd_path).map_err(|source| BootError::ReadInitrd {
            path: initrd_path.display().to_string(),
            source,
        })?;
        let page_size = host_page_size().get();
        let after_kernel = loaded.kernel_end.max(LOW_BIOS_END.raw());
        let initrd_gpa = (after_kernel + page_size - 1) & !(page_size - 1);
        let initrd_len = u64::try_from(initrd_bytes.len()).expect("initrd length fits in u64");
        let initrd_end =
            initrd_gpa
                .checked_add(initrd_len)
                .ok_or(BootError::InitrdOutOfBounds {
                    size: initrd_len,
                    kernel_end: loaded.kernel_end,
                })?;
        if initrd_end > plan.low_ram_len {
            return Err(BootError::InitrdOutOfBounds {
                size: initrd_len,
                kernel_end: loaded.kernel_end,
            });
        }
        boot_mem
            .write_slice(&initrd_bytes, GuestAddress(initrd_gpa))
            .map_err(|err| BootError::WriteGuestMemory {
                what: "initrd",
                detail: err.to_string(),
            })?;
        modlist = Some(hvm_modlist_entry {
            paddr: initrd_gpa,
            size: initrd_len,
            cmdline_paddr: 0,
            reserved: 0,
        });
    }

    // Build E820 table, explicitly reserving [0x9fc00, 0x100000) so memblock preserves the MP
    // table and BIOS window (Linux PVH only auto-reserves [0xa0000, 0x100000)).
    let mut memmap = Vec::with_capacity(4);
    memmap.push(hvm_memmap_table_entry {
        addr: 0,
        size: EBDA_RESERVED_START.raw(),
        type_: E820_TYPE_RAM,
        reserved: 0,
    });
    memmap.push(hvm_memmap_table_entry {
        addr: EBDA_RESERVED_START.raw(),
        size: LOW_BIOS_END.raw() - EBDA_RESERVED_START.raw(),
        type_: E820_TYPE_RESERVED,
        reserved: 0,
    });
    if plan.low_ram_len > LOW_BIOS_END.raw() {
        memmap.push(hvm_memmap_table_entry {
            addr: LOW_BIOS_END.raw(),
            size: plan.low_ram_len - LOW_BIOS_END.raw(),
            type_: E820_TYPE_RAM,
            reserved: 0,
        });
    }
    if plan.high_ram_len > 0 {
        memmap.push(hvm_memmap_table_entry {
            addr: HIGH_RAM_START.raw(),
            size: plan.high_ram_len,
            type_: E820_TYPE_RAM,
            reserved: 0,
        });
    }

    let mut start_info = hvm_start_info {
        magic: XEN_HVM_START_MAGIC_VALUE,
        version: 1,
        cmdline_paddr: CMDLINE_GPA.raw(),
        memmap_paddr: HVM_MEMMAP_GPA.raw(),
        memmap_entries: u32::try_from(memmap.len()).expect("E820 count fits in u32"),
        rsdp_paddr: 0,
        ..Default::default()
    };

    if modlist.is_some() {
        start_info.nr_modules = 1;
        start_info.modlist_paddr = HVM_MODLIST_GPA.raw();
    }

    let mut boot_params =
        BootParams::new::<hvm_start_info>(&start_info, GuestAddress(HVM_START_INFO_GPA.raw()));
    boot_params.set_sections(&memmap, GuestAddress(HVM_MEMMAP_GPA.raw()));
    if let Some(module) = modlist {
        boot_params.set_modules(&[module], GuestAddress(HVM_MODLIST_GPA.raw()));
    }

    PvhBootConfigurator::write_bootparams::<GuestMemoryMmap<()>>(&boot_params, boot_mem).map_err(
        |err| BootError::WriteGuestMemory {
            what: "hvm_start_info",
            detail: err.to_string(),
        },
    )?;

    if let (Some(initrd_path), Some(module)) = (&boot.initrd, modlist) {
        info_unlimited!(
            "Loaded PVH kernel '{}' (entry={:#x}, kernel_end={:#x}) and initrd '{}' (gpa={:#x}, size={} KiB)",
            boot.kernel.display(),
            entry_addr.raw(),
            loaded.kernel_end,
            initrd_path.display(),
            module.paddr,
            module.size >> 10
        );
    } else {
        info_unlimited!(
            "Loaded PVH kernel '{}' (entry={:#x}, kernel_end={:#x}, initrd=none)",
            boot.kernel.display(),
            entry_addr.raw(),
            loaded.kernel_end
        );
    }

    Ok(entry_addr)
}
