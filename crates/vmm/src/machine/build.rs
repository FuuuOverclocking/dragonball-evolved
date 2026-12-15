//! PVH guest machine assembly from pure layout/CPU builders and KVM/memory shells.

use std::io::{self, Write};
use std::num::NonZeroU8;
use std::path::Path;

use kvm_bindings::Msrs;
use memory::{
    AdapterError, HostMemory, ShellError, boot_guest_memory, host_page_size, project_memslots,
};
use primitive::{MemslotId, VcpuId};
use vm_memory::GuestMemoryError;
use vmm_sys_util::eventfd::{EFD_NONBLOCK, EventFd};

use crate::arch::x86_64::acpi::{AcpiError, build_acpi_tables, write_acpi_tables};
use crate::arch::x86_64::cpu::{
    boot_fpu, boot_msrs, patch_cpuid, pvh_regs, pvh_sregs, set_lint_delivery_modes, write_boot_gdt,
};
use crate::arch::x86_64::memory::{LayoutError, plan_guest_ram};
use crate::arch::x86_64::pvh::{BootError, load_pvh_kernel};
use crate::devices::serial::{COM1_GSI, SerialPort};
use crate::kvm::{KvmContext, KvmError, KvmVcpu, KvmVm, MemslotFlags};

/// Assembled guest machine owning its vCPUs, serial console, KVM VM, and host backing memory.
///
/// Field declaration order encodes teardown drop order: vCPUs and devices drop first, then
/// [`KvmVm`], and [`HostMemory`] drops last so guest HVAs remain mapped until KVM and all
/// device owners have been released.
pub(crate) struct Machine {
    pub vcpus: Vec<KvmVcpu>,
    pub serial: SerialPort,
    pub vm: KvmVm,
    pub host: HostMemory,
}

/// Parameters required to assemble a PVH guest machine.
pub(crate) struct MachineConfig<'a> {
    pub vcpu_count: NonZeroU8,
    pub mem_size: u64,
    pub kernel: &'a Path,
    pub cmdline: &'a str,
}

/// Errors returned while assembling a PVH guest machine.
#[derive(Debug, thiserror::Error)]
pub(crate) enum BuildError {
    #[error("plan guest RAM layout: {0}")]
    Layout(#[from] LayoutError),
    #[error("build ACPI tables: {0}")]
    Acpi(#[from] AcpiError),
    #[error("realize host memory: {0}")]
    HostMemory(#[from] ShellError),
    #[error("KVM setup failed: {0}")]
    Kvm(#[from] KvmError),
    #[error("create boot guest memory adapter: {0}")]
    BootAdapter(#[from] AdapterError),
    #[error("load PVH kernel: {0}")]
    BootKernel(#[from] BootError),
    #[error("write ACPI tables into guest memory: {0}")]
    WriteAcpi(#[source] GuestMemoryError),
    #[error("write boot GDT/IDT into guest memory: {0}")]
    WriteBootGdt(#[from] GuestMemoryError),
    #[error("create COM1 irqfd eventfd: {0}")]
    EventFd(#[source] io::Error),
    #[error("memslot {0:?} is not mapped in host memory")]
    MemslotNotMapped(MemslotId),
    #[error("build KVM MSR list: {0}")]
    MsrsFam(#[from] vmm_sys_util::fam::Error),
    #[error("KVM_SET_MSRS wrote {written} of {expected} boot MSRs")]
    MsrsIncomplete { expected: usize, written: usize },
}

/// Assembles a ready-to-run PVH guest machine with `config.vcpu_count` vCPUs.
///
/// vCPU 0 (the BSP) is created first and initialized for 32-bit protected-mode PVH entry;
/// secondary vCPUs (APs) receive CPUID, boot MSRs, and LAPIC configuration while staying in KVM's
/// wait-for-SIPI state until the guest brings them up via INIT-SIPI through the in-kernel LAPIC.
pub(crate) fn build_pvh_machine(
    ctx: &KvmContext,
    config: &MachineConfig<'_>,
    console: Box<dyn Write + Send>,
) -> Result<Machine, BuildError> {
    // Validate RAM layout and ACPI/vCPU count before allocating host memory or opening a KVM VM.
    let map = plan_guest_ram(config.mem_size, host_page_size())?;
    let acpi = build_acpi_tables(config.vcpu_count)?;

    // Declare `host` before `vm` so an early error return still drops `vm` before `host`.
    let mut host = HostMemory::new(config.mem_size)?;
    host.realize(&map)?;

    let vm = KvmVm::create(ctx)?;
    vm.disable_slot_zap_all()?;

    for (slot, spec) in project_memslots(&map) {
        let host_addr = host
            .memslot_host_addr(&spec)
            .ok_or(BuildError::MemslotNotMapped(slot))?;
        let flags = MemslotFlags {
            log_dirty_pages: false,
            read_only: spec.read_only,
        };
        // SAFETY: `host` outlives `vm` (both on early return and inside `Machine`) and no RAM
        // region is unmapped at runtime, so `host_addr` stays mapped for `spec.range.len()` bytes
        // until after `vm` is dropped.
        unsafe { vm.set_memslot(slot, spec.range, host_addr, flags) }?;
    }

    let vm = vm.create_irqchip()?;

    // SAFETY: `host` outlives `boot_mem`, no region is unmapped while active, and no vCPU has
    // been created or entered `KVM_RUN` yet.
    let boot_mem = unsafe { boot_guest_memory(&host, &map) }?;
    write_acpi_tables(&boot_mem, &acpi).map_err(BuildError::WriteAcpi)?;
    let boot = load_pvh_kernel(&boot_mem, &map, config.kernel, config.cmdline, acpi.rsdp)?;
    write_boot_gdt(&boot_mem)?;
    drop(boot_mem);

    let msr_entries = boot_msrs();
    let msrs = Msrs::from_entries(&msr_entries)?;
    let total_vcpus = config.vcpu_count.get();
    let mut vcpus = Vec::with_capacity(usize::from(total_vcpus));

    // vCPU 0 must be created first because KVM treats index 0 as the reset BSP.
    for i in 0..total_vcpus {
        let id = VcpuId::new(u32::from(i));
        let vcpu = vm.create_vcpu(id)?;

        let mut cpuid = ctx.supported_cpuid().clone();
        patch_cpuid(cpuid.as_mut_slice(), id, u32::from(total_vcpus));
        vcpu.set_cpuid2(&cpuid)?;

        let written = vcpu.set_msrs(&msrs)?;
        if written != msr_entries.len() {
            return Err(BuildError::MsrsIncomplete {
                expected: msr_entries.len(),
                written,
            });
        }

        if i == 0 {
            let sregs = pvh_sregs(vcpu.sregs()?);
            vcpu.set_sregs(&sregs)?;
            vcpu.set_regs(&pvh_regs(boot))?;
            vcpu.set_fpu(&boot_fpu())?;
        }
        // APs stay in KVM's wait-for-SIPI state and the guest starts them with INIT-SIPI through
        // the in-kernel LAPIC.

        let mut lapic = vcpu.lapic()?;
        set_lint_delivery_modes(&mut lapic);
        vcpu.set_lapic(&lapic)?;

        vcpus.push(vcpu);
    }

    let irq_evt = EventFd::new(EFD_NONBLOCK).map_err(BuildError::EventFd)?;
    vm.register_irqfd(&irq_evt, COM1_GSI)?;
    let serial = SerialPort::new(irq_evt, console);

    Ok(Machine {
        vcpus,
        serial,
        vm,
        host,
    })
}
