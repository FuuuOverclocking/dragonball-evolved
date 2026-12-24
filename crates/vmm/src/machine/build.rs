//! PVH guest machine assembly from pure layout/CPU builders and KVM/memory shells.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::Arc;

use api::ApiErrorKind;
use kvm_bindings::Msrs;
use memory::{
    AdapterError, HostMemory, LeaseTable, MemoryMap, QsbrDomain, ShellError, ViewCell, ViewError,
    ViewSnapshot,
};
use pci::Ecam;
use primitive::{FunctionPath, GpaRange, MemslotId, VcpuId};
use virtio::{Backend, BlockBackend, ConsoleBackend, Transport};
use vm_memory::GuestMemoryError;
use vmm_sys_util::eventfd::{EFD_NONBLOCK, EventFd};

use crate::arch::x86_64::acpi::{self, AcpiError, PciHostWindows};
use crate::arch::x86_64::cpu;
use crate::arch::x86_64::layout::{
    AMD_HT_HOLE_START, PCI_ECAM_START, PCI_MMIO32_SIZE, PCI_MMIO32_START,
};
use crate::arch::x86_64::memory::{LayoutError, plan_guest_ram};
use crate::arch::x86_64::pvh::{self, BootError};
use crate::devices::Devices;
use crate::devices::pci::{AddFunctionError, BarTarget, PciHost, Placement};
use crate::devices::serial::SerialPort;
use crate::devices::virtio::VirtioDevice;
use crate::endpoint::Output;
use crate::host::HostCapabilities;
use crate::kvm::{FrozenClock, KvmContext, KvmError, KvmVcpu, KvmVm, MemslotFlags};
use crate::machine::spec::Disk;
use crate::machine::{DeviceSpec, MachineSpec};
use crate::worker::{self, Worker};

/// Assembled guest machine owning its vCPUs, devices, KVM VM, and host backing memory.
///
/// Field declaration order encodes teardown drop order: vCPUs and devices drop first, then
/// [`KvmVm`], and [`HostMemory`] drops last so guest HVAs remain mapped until KVM and all
/// device owners have been released.
pub(crate) struct Machine {
    pub vcpus: Vec<KvmVcpu>,
    pub workers: Vec<Worker>,
    pub devices: Devices,
    pub vm: KvmVm,
    pub host_mem: HostMemory,
    pub memory: MemoryMap,
    pub spec: DeviceSpec,
    /// When the clocks stopped, if the machine goes on from a snapshot.
    pub frozen_clock: Option<FrozenClock>,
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
    #[error("load what to boot: {0}")]
    BootKernel(#[from] BootError),
    #[error("write ACPI tables into guest memory: {0}")]
    WriteAcpi(#[source] GuestMemoryError),
    #[error("write boot GDT/IDT into guest memory: {0}")]
    WriteBootGdt(#[from] GuestMemoryError),
    #[error("create an eventfd: {0}")]
    EventFd(#[source] io::Error),
    #[error("memslot {0:?} is not mapped in host memory")]
    MemslotNotMapped(MemslotId),
    #[error("build KVM MSR list: {0}")]
    MsrsFam(#[from] vmm_sys_util::fam::Error),
    #[error("KVM_SET_MSRS wrote {written} of {expected} boot MSRs")]
    MsrsIncomplete { expected: usize, written: usize },
    #[error("open disk {id:?}: {source}")]
    OpenDisk { id: String, source: io::Error },
    #[error("create the view of guest memory: {0}")]
    View(#[from] ViewError),
    #[error("add a virtio device to the PCI bus: {0}")]
    AddFunction(#[from] AddFunctionError),
}

impl BuildError {
    pub(crate) fn api_kind(&self) -> ApiErrorKind {
        match self {
            Self::BootKernel(_) | Self::OpenDisk { .. } => ApiErrorKind::InvalidArgument,
            _ => ApiErrorKind::Internal,
        }
    }
}

/// Returns the GPA just past the highest region of `map`, which the host reservation must reach.
/// Returns `None` if it has none, or one where no VM can have RAM.
///
/// RAM above the 32-bit MMIO hole is relocated past 4 GiB, so this can exceed the RAM size.
pub(crate) fn gpa_limit(map: &MemoryMap) -> Option<u64> {
    let last = map.regions().map(|(range, _)| range.last()).max()?;
    (last < AMD_HT_HOLE_START).then(|| last.raw() + 1)
}

/// Places the PCI host bridge, with bus 0 and one bus for each root port.
fn pci_windows(ports: u8) -> PciHostWindows {
    PciHostWindows {
        ecam: Ecam::new(PCI_ECAM_START, ports).expect("the ECAM window is aligned for 256 buses"),
        mmio32: GpaRange::from_start_len(PCI_MMIO32_START, PCI_MMIO32_SIZE)
            .expect("PCI BAR window valid"),
    }
}

/// Host side of the character devices of a machine.
#[derive(Default)]
pub(crate) struct Consoles {
    /// Takes the output of the serial port, if the machine has one.
    pub serial: Option<Output>,
    pub virtio: Vec<ConsoleBackend>,
}

/// Assembles a ready-to-run PVH guest machine described by `spec` on a host with `caps`. Its
/// character devices are those in `consoles`.
///
/// vCPU 0 (the BSP) is created first and initialized for 32-bit protected-mode PVH entry;
/// secondary vCPUs (APs) receive CPUID, boot MSRs, and LAPIC configuration while staying in KVM's
/// wait-for-SIPI state until the guest brings them up via INIT-SIPI through the in-kernel LAPIC.
pub(crate) fn build_machine(
    ctx: &KvmContext,
    caps: &HostCapabilities,
    spec: &MachineSpec,
    consoles: Consoles,
) -> Result<Machine, BuildError> {
    // Validate RAM layout and ACPI/vCPU count before allocating host memory or opening a KVM VM.
    let map = plan_guest_ram(spec.mem_size(), caps.page_size)?;
    let pci = pci_windows(spec.devices().root_ports());
    let tables = acpi::build_acpi_tables(spec.vcpu_count(), &pci)?;
    let disks = open_disks(spec.devices())?;

    let limit = gpa_limit(&map).expect("RAM is planned to end where it can");
    // Declare `host_mem` before `vm` so an early error return still drops `vm` before `host_mem`.
    let mut host_mem = HostMemory::new(limit)?;
    host_mem.realize(&map)?;
    // SAFETY: `host_mem` outlives `vm`, both on early return and inside `Machine`, and no RAM region
    // is unmapped at runtime.
    let vm = unsafe { create_vm(ctx, &map, &host_mem) }?;

    // SAFETY: `host_mem` outlives `boot_mem`, no region is unmapped while active, and no vCPU has
    // been created or entered `KVM_RUN` yet.
    let boot_mem = unsafe { memory::boot_guest_memory(&host_mem, &map) }?;
    acpi::write_acpi_tables(&boot_mem, &tables).map_err(BuildError::WriteAcpi)?;
    let boot = pvh::load_pvh_kernel(
        &boot_mem,
        &map,
        spec.kernel(),
        spec.initrd(),
        spec.cmdline(),
        tables.rsdp,
    )?;
    cpu::write_boot_gdt(&boot_mem)?;
    drop(boot_mem);

    let msr_entries = cpu::boot_msrs();
    let msrs = Msrs::from_entries(&msr_entries)?;
    let total_vcpus = spec.vcpu_count().get();
    let mut vcpus = Vec::with_capacity(usize::from(total_vcpus));

    // vCPU 0 must be created first because KVM treats index 0 as the reset BSP.
    for i in 0..total_vcpus {
        let vcpu = create_vcpu(ctx, &vm, i, total_vcpus)?;

        let written = vcpu.set_msrs(&msrs)?;
        if written != msr_entries.len() {
            return Err(BuildError::MsrsIncomplete {
                expected: msr_entries.len(),
                written,
            });
        }

        if i == 0 {
            let sregs = cpu::pvh_sregs(vcpu.sregs()?);
            vcpu.set_sregs(&sregs)?;
            vcpu.set_regs(&cpu::pvh_regs(boot))?;
            vcpu.set_fpu(&cpu::boot_fpu())?;
        }
        // APs stay in KVM's wait-for-SIPI state and the guest starts them with INIT-SIPI through
        // the in-kernel LAPIC.

        let mut lapic = vcpu.lapic()?;
        cpu::set_lint_delivery_modes(&mut lapic);
        vcpu.set_lapic(&lapic)?;

        vcpus.push(vcpu);
    }

    let (devices, workers) = create_devices(&vm, spec.devices(), disks, consoles, &map, &host_mem)?;
    Ok(Machine {
        vcpus,
        workers,
        devices,
        vm,
        host_mem,
        memory: map,
        spec: spec.devices().clone(),
        frozen_clock: None,
    })
}

pub(super) fn open_disks(spec: &DeviceSpec) -> Result<Vec<BlockBackend>, BuildError> {
    let open = |disk: &Disk| {
        BlockBackend::open(&disk.path, disk.read_only, &disk.id).map_err(|source| {
            BuildError::OpenDisk {
                id: disk.id.clone(),
                source,
            }
        })
    };
    spec.disks().iter().map(open).collect()
}

/// Creates a VM with the memory in `host_mem` that `map` describes, and interrupt controllers.
///
/// # Safety
///
/// `host_mem` must outlive the VM, and keep the regions of `map` mapped until then.
pub(super) unsafe fn create_vm(
    ctx: &KvmContext,
    map: &MemoryMap,
    host_mem: &HostMemory,
) -> Result<KvmVm, BuildError> {
    let vm = KvmVm::create(ctx)?;
    vm.disable_slot_zap_all()?;
    for (slot, spec) in memory::project_memslots(map) {
        let host_addr = host_mem
            .memslot_host_addr(&spec)
            .ok_or(BuildError::MemslotNotMapped(slot))?;
        let flags = MemslotFlags {
            log_dirty_pages: false,
            read_only: spec.read_only,
        };
        // SAFETY: `host_addr` is mapped for `spec.range.len()` bytes, and the caller sees to it that
        // it stays so until after `vm` is dropped.
        unsafe { vm.set_memslot(slot, spec.range, host_addr, flags) }?;
    }
    Ok(vm.create_irqchip()?)
}

/// Creates vCPU `index` of `total`, with nothing but its CPUID.
pub(super) fn create_vcpu(
    ctx: &KvmContext,
    vm: &KvmVm,
    index: u8,
    total: u8,
) -> Result<KvmVcpu, KvmError> {
    let id = VcpuId::new(u32::from(index));
    let vcpu = vm.create_vcpu(id)?;
    let mut cpuid = ctx.supported_cpuid().clone();
    cpu::patch_cpuid(cpuid.as_mut_slice(), id, u32::from(total));
    vcpu.set_cpuid2(&cpuid)?;
    Ok(vcpu)
}

/// Creates the devices that `spec` describes, with `disks` and `consoles` as their host side.
pub(super) fn create_devices(
    vm: &KvmVm,
    spec: &DeviceSpec,
    disks: Vec<BlockBackend>,
    consoles: Consoles,
    map: &MemoryMap,
    host_mem: &HostMemory,
) -> Result<(Devices, Vec<Worker>), BuildError> {
    let serial = consoles
        .serial
        .map(|output| {
            let irq_evt = EventFd::new(EFD_NONBLOCK).map_err(BuildError::EventFd)?;
            let port = SerialPort::new(irq_evt, output);
            port.connect(vm)?;
            Ok::<_, BuildError>(port)
        })
        .transpose()?;
    let windows = pci_windows(spec.root_ports());
    let mut pci = PciHost::new(windows.ecam, windows.mmio32);
    let disks = disks
        .into_iter()
        .map(|disk| (Backend::Block(disk), spec.disk_placement()));
    let virtio_consoles = consoles
        .virtio
        .into_iter()
        .map(|console| (Backend::Console(console), Placement::RootBus));
    let backends = disks.chain(virtio_consoles).collect();
    let (virtio, workers) = add_virtio_devices(&mut pci, backends, map, host_mem)?;
    let devices = Devices {
        serial,
        pci,
        virtio,
    };
    Ok((devices, workers))
}

/// Creates a PCI function for each of `backends`, in this order.
fn add_virtio_devices(
    pci: &mut PciHost,
    backends: Vec<(Backend, Placement)>,
    map: &MemoryMap,
    host_mem: &HostMemory,
) -> Result<(BTreeMap<FunctionPath, VirtioDevice>, Vec<Worker>), BuildError> {
    if backends.is_empty() {
        return Ok(Default::default());
    }
    // Guest memory never changes yet, so this first snapshot is also the last.
    let snapshot = ViewSnapshot::build(
        0,
        map,
        host_mem,
        &[],
        &BTreeSet::new(),
        &mut LeaseTable::new(),
        &BTreeMap::new(),
    )?;
    let memory = Arc::new(ViewCell::new(Box::new(snapshot)));
    let domain = Arc::new(QsbrDomain::new(backends.len()));

    let mut devices = BTreeMap::new();
    let mut workers = Vec::new();
    for (backend, placement) in backends {
        let description = backend.description();
        let queues = description.queue_sizes.len() as u16;
        let transport = Transport::new(description);
        let (path, interrupts) = pci.add_function(transport.pci_function(), placement)?;
        let (handle, worker) = worker::new_worker(path, backend.kind(), Arc::clone(&domain))
            .map_err(BuildError::EventFd)?;
        for queue in 0..queues {
            let (bar, offset) = Transport::doorbell(queue);
            let doorbell = handle.doorbell().try_clone().map_err(BuildError::EventFd)?;
            pci.add_doorbell(BarTarget { path, bar, offset }, doorbell);
        }
        let memory = Arc::clone(&memory);
        let device = VirtioDevice::new(path, transport, backend, interrupts, memory, handle);
        devices.insert(path, device);
        workers.push(worker);
    }
    Ok((devices, workers))
}

#[cfg(test)]
mod tests {
    use memory::HostMemory;

    use super::gpa_limit;
    use crate::arch::x86_64::memory::plan_guest_ram;
    use crate::host::HostCapabilities;

    #[test]
    fn host_memory_reaches_ram_relocated_above_4_gib() {
        let size = 4 << 30;
        let map = plan_guest_ram(size, HostCapabilities::probe().page_size).unwrap();
        let limit = gpa_limit(&map).unwrap();
        assert!(
            limit > size,
            "limit {limit:#x} should cover RAM relocated past 4 GiB"
        );

        let mut host_mem = HostMemory::new(limit).unwrap();
        host_mem.realize(&map).unwrap();
    }
}
