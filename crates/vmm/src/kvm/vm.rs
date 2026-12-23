use std::collections::BTreeMap;
use std::marker::PhantomData;
use std::ptr::NonNull;
use std::sync::Arc;

use kvm_bindings::{
    KVM_CAP_DISABLE_QUIRKS2, KVM_CAP_EXCEPTION_PAYLOAD, KVM_CAP_X86_TRIPLE_FAULT_EVENT,
    KVM_CAP_XSAVE2, KVM_IRQ_ROUTING_IRQCHIP, KVM_IRQ_ROUTING_MSI, KVM_IRQCHIP_IOAPIC,
    KVM_IRQCHIP_PIC_MASTER, KVM_IRQCHIP_PIC_SLAVE, KVM_MEM_LOG_DIRTY_PAGES, KVM_MEM_READONLY,
    KVM_PIT_SPEAKER_DUMMY, KVM_X86_QUIRK_SLOT_ZAP_ALL, KvmIrqRouting, kvm_clock_data,
    kvm_enable_cap, kvm_irq_routing_entry, kvm_irqchip, kvm_pit_config, kvm_pit_state2,
    kvm_userspace_memory_region,
};
use kvm_ioctls::{IoEventAddress, NoDatamatch, VmFd};
use primitive::{Gpa, GpaRange, Gsi, MemslotId, MsiMessage, VcpuId};
use vmm_sys_util::eventfd::EventFd;

use crate::arch::x86_64::layout::{KVM_IDENTITY_MAP_START, KVM_TSS_START};
use crate::kvm::context::KvmContext;
use crate::kvm::error::{KvmError, KvmOp, kvm_op};
use crate::kvm::state::StateLayout;
use crate::kvm::vcpu::KvmVcpu;

/// Pins of the in-kernel IOAPIC, which GSIs `0..IOAPIC_PINS` are wired to.
const IOAPIC_PINS: u32 = 24;

/// Pins of the two cascaded in-kernel PICs, which share the lowest GSIs with the IOAPIC.
const PIC_PINS: u32 = 16;

/// Pins of one PIC.
const PIC_CHIP_PINS: u32 = 8;

/// First GSI that no interrupt controller pin uses, and so is free for MSIs.
pub(crate) const FIRST_MSI_GSI: Gsi = Gsi::new(IOAPIC_PINS);

/// Last GSI that KVM can route (`KVM_MAX_IRQ_ROUTES` is 4096).
pub(crate) const LAST_MSI_GSI: Gsi = Gsi::new(4095);

/// Typestate: the VM exists (identity map and TSS set) but no device is registered on the KVM
/// io bus yet.
///
/// Register all initial memslots in this state. Since Linux 6.18, `kvm_io_bus_register_dev`
/// (irqchip, PIT2, ioeventfd) frees the old bus with `call_srcu`, which starts a normal SRCU
/// grace period whose worker sleeps on a jiffy timer; the next memslot update
/// (`synchronize_srcu_expedited`) cannot wake it early and waits 2-3 jiffies even with no
/// readers (2-3 ms at HZ=1000, 20-30 ms at HZ=100). Every interleaving of io bus registration
/// and memslot updates pays this once more. vCPUs cannot be created in this state.
pub(crate) struct NoIrqchip;

/// Typestate: in-kernel IRQCHIP and PIT2 exist; vCPUs may be created.
///
/// Memslots can still be changed (runtime hotplug), paying the wait described on
/// [`NoIrqchip`] after each io bus registration. On Intel VMX and on AMD with AVIC, creating
/// the first vCPU registers KVM's private APIC access page memslot and pays that wait once;
/// schedule slow non-KVM setup (e.g. loading the kernel image) between `create_irqchip` and the
/// first `create_vcpu` to hide it.
pub(crate) struct IrqchipReady;

/// Exclusive owner of a KVM VM file descriptor.
pub(crate) struct KvmVm<S = IrqchipReady> {
    fd: VmFd,
    layout: Arc<StateLayout>,
    _state: PhantomData<S>,
}

/// Flags applied to a KVM memory slot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct MemslotFlags {
    pub log_dirty_pages: bool,
    pub read_only: bool,
}

impl KvmVm<NoIrqchip> {
    /// Creates the VM and sets the identity map and TSS addresses (both required before vCPUs).
    pub(crate) fn create(ctx: &KvmContext) -> Result<Self, KvmError> {
        let fd = ctx.fd.create_vm().map_err(kvm_op(KvmOp::CreateVm))?;
        fd.set_identity_map_address(KVM_IDENTITY_MAP_START.raw())
            .map_err(kvm_op(KvmOp::SetIdentityMapAddr))?;
        let tss_addr = usize::try_from(KVM_TSS_START.raw()).expect("TSS address fits in usize");
        fd.set_tss_address(tss_addr)
            .map_err(kvm_op(KvmOp::SetTssAddr))?;
        // These have KVM tell apart what is pending in a vCPU, so that reading its state does not
        // change it, and nothing of it is lost.
        for cap in [KVM_CAP_EXCEPTION_PAYLOAD, KVM_CAP_X86_TRIPLE_FAULT_EVENT] {
            if fd.check_extension_raw(cap.into()) > 0 {
                let enable = kvm_enable_cap {
                    cap,
                    args: [1, 0, 0, 0],
                    ..Default::default()
                };
                fd.enable_cap(&enable).map_err(kvm_op(KvmOp::EnableCap))?;
            }
        }
        let layout = StateLayout {
            msrs: Arc::clone(&ctx.state_msrs),
            xsave_size: usize::try_from(fd.check_extension_raw(KVM_CAP_XSAVE2.into()))
                .unwrap_or_default(),
        };
        Ok(Self {
            fd,
            layout: Arc::new(layout),
            _state: PhantomData,
        })
    }

    /// Disables `KVM_X86_QUIRK_SLOT_ZAP_ALL` so deleting or moving a memslot only zaps that slot's
    /// SPTEs instead of all SPTEs in the VM (`linux/arch/x86/kvm/mmu/mmu.c`
    /// `kvm_arch_flush_shadow_memslot`).
    ///
    /// VM-wide configuration, so it is only offered before vCPUs can exist.
    pub(crate) fn disable_slot_zap_all(&self) -> Result<(), KvmError> {
        let cap = kvm_enable_cap {
            cap: KVM_CAP_DISABLE_QUIRKS2,
            args: [u64::from(KVM_X86_QUIRK_SLOT_ZAP_ALL), 0, 0, 0],
            ..Default::default()
        };
        self.fd.enable_cap(&cap).map_err(kvm_op(KvmOp::EnableCap))
    }

    /// Creates the in-kernel IRQCHIP, then PIT2 (which requires the irqchip).
    ///
    /// Register initial memslots before calling this.
    pub(crate) fn create_irqchip(self) -> Result<KvmVm<IrqchipReady>, KvmError> {
        self.fd
            .create_irq_chip()
            .map_err(kvm_op(KvmOp::CreateIrqchip))?;
        self.fd
            .create_pit2(kvm_pit_config {
                flags: KVM_PIT_SPEAKER_DUMMY,
                ..Default::default()
            })
            .map_err(kvm_op(KvmOp::CreatePit2))?;
        Ok(KvmVm {
            fd: self.fd,
            layout: self.layout,
            _state: PhantomData,
        })
    }
}

impl<S> KvmVm<S> {
    /// Registers or updates a guest memory slot backed by host memory.
    ///
    /// # Safety
    /// `host` must point to `range.len()` bytes that remain mapped and valid until this slot
    /// is deleted or the VM is dropped. The single intended caller is `vmm::machine`, which
    /// owns both this VM and the host backings.
    pub(crate) unsafe fn set_memslot(
        &self,
        slot: MemslotId,
        range: GpaRange,
        host: NonNull<u8>,
        flags: MemslotFlags,
    ) -> Result<(), KvmError> {
        let host_addr = u64::try_from(host.as_ptr() as usize).expect("host pointer fits in u64");
        let region = to_kvm_memory_region(slot, range.start(), range.len(), host_addr, flags);
        // SAFETY: Upheld by caller: `host` points to `range.len()` valid mapped bytes until
        // the slot is deleted or this `KvmVm` is dropped.
        unsafe { self.fd.set_user_memory_region(region) }
            .map_err(kvm_op(KvmOp::SetUserMemoryRegion))
    }

    /// Unregisters a previously-configured guest memory slot.
    pub(crate) fn delete_memslot(&self, slot: MemslotId) -> Result<(), KvmError> {
        let region = to_kvm_memory_region(slot, 0.into(), 0, 0, MemslotFlags::default());
        // SAFETY: `memory_size == 0` deletes the slot and references no userspace memory.
        unsafe { self.fd.set_user_memory_region(region) }
            .map_err(kvm_op(KvmOp::SetUserMemoryRegion))
    }
}

impl KvmVm<IrqchipReady> {
    /// Creates a vCPU belonging to this VM.
    pub(crate) fn create_vcpu(&self, id: VcpuId) -> Result<KvmVcpu, KvmError> {
        let fd = self
            .fd
            .create_vcpu(u64::from(id.raw()))
            .map_err(kvm_op(KvmOp::CreateVcpu))?;
        Ok(KvmVcpu::new(id, fd, Arc::clone(&self.layout)))
    }

    /// Returns the state of the PIC or IOAPIC called `chip_id`.
    pub(super) fn irqchip(&self, chip_id: u32) -> Result<kvm_irqchip, KvmError> {
        let mut chip = kvm_irqchip {
            chip_id,
            ..Default::default()
        };
        self.fd
            .get_irqchip(&mut chip)
            .map_err(kvm_op(KvmOp::GetIrqchip))?;
        Ok(chip)
    }

    pub(super) fn set_irqchip(&self, chip: &kvm_irqchip) -> Result<(), KvmError> {
        self.fd.set_irqchip(chip).map_err(kvm_op(KvmOp::SetIrqchip))
    }

    pub(super) fn pit(&self) -> Result<kvm_pit_state2, KvmError> {
        self.fd.get_pit2().map_err(kvm_op(KvmOp::GetPit2))
    }

    pub(super) fn set_pit(&self, pit: &kvm_pit_state2) -> Result<(), KvmError> {
        self.fd.set_pit2(pit).map_err(kvm_op(KvmOp::SetPit2))
    }

    pub(super) fn clock(&self) -> Result<kvm_clock_data, KvmError> {
        self.fd.get_clock().map_err(kvm_op(KvmOp::GetClock))
    }

    pub(super) fn set_clock(&self, clock: &kvm_clock_data) -> Result<(), KvmError> {
        self.fd.set_clock(clock).map_err(kvm_op(KvmOp::SetClock))
    }

    /// Raises and lowers `gsi`. The interrupt controllers have taken note when this returns.
    pub(crate) fn pulse_irq(&self, gsi: Gsi) -> Result<(), KvmError> {
        for active in [true, false] {
            self.fd
                .set_irq_line(gsi.raw(), active)
                .map_err(kvm_op(KvmOp::SetIrqLine))?;
        }
        Ok(())
    }

    /// Registers an `eventfd` to inject interrupts on `gsi` via the in-kernel IRQCHIP.
    pub(crate) fn register_irqfd(&self, evt: &EventFd, gsi: Gsi) -> Result<(), KvmError> {
        self.fd
            .register_irqfd(evt, gsi.raw())
            .map_err(kvm_op(KvmOp::RegisterIrqfd))
    }

    /// Undoes [`Self::register_irqfd`]. Every signal before that has been injected when this
    /// returns, and the counter of `evt` is zero; later signals add to it.
    pub(crate) fn unregister_irqfd(&self, evt: &EventFd, gsi: Gsi) -> Result<(), KvmError> {
        self.fd
            .unregister_irqfd(evt, gsi.raw())
            .map_err(kvm_op(KvmOp::UnregisterIrqfd))
    }

    /// Has writes that start at `addr` signal `evt` instead of causing an exit, whatever their
    /// length and value. Fails if they already signal another one.
    pub(crate) fn register_ioeventfd(&self, evt: &EventFd, addr: Gpa) -> Result<(), KvmError> {
        self.fd
            .register_ioevent(evt, &IoEventAddress::Mmio(addr.raw()), NoDatamatch)
            .map_err(kvm_op(KvmOp::RegisterIoeventfd))
    }

    /// Undoes [`Self::register_ioeventfd`].
    pub(crate) fn unregister_ioeventfd(&self, evt: &EventFd, addr: Gpa) -> Result<(), KvmError> {
        self.fd
            .unregister_ioevent(evt, &IoEventAddress::Mmio(addr.raw()), NoDatamatch)
            .map_err(kvm_op(KvmOp::UnregisterIoeventfd))
    }

    /// Has each GSI in `messages` send its MSI, and no other GSI from [`FIRST_MSI_GSI`] on send
    /// any. The GSIs below stay wired to the interrupt controllers.
    pub(crate) fn set_msi_routes(
        &self,
        messages: &BTreeMap<Gsi, MsiMessage>,
    ) -> Result<(), KvmError> {
        let msis = messages
            .iter()
            .map(|(&gsi, &message)| msi_route(gsi, message));
        let entries: Vec<_> = irqchip_routes().chain(msis).collect();
        let routing = KvmIrqRouting::from_entries(&entries)
            .map_err(|_| kvm_ioctls::Error::new(libc::E2BIG))
            .map_err(kvm_op(KvmOp::SetGsiRouting))?;
        self.fd
            .set_gsi_routing(&routing)
            .map_err(kvm_op(KvmOp::SetGsiRouting))
    }
}

/// Returns the routes KVM sets up when it creates the irqchip, which setting any route replaces.
fn irqchip_routes() -> impl Iterator<Item = kvm_irq_routing_entry> {
    let route = |gsi, irqchip, pin| {
        let mut entry = kvm_irq_routing_entry {
            gsi,
            type_: KVM_IRQ_ROUTING_IRQCHIP,
            ..Default::default()
        };
        entry.u.irqchip.irqchip = irqchip;
        entry.u.irqchip.pin = pin;
        entry
    };
    let ioapic = (0..IOAPIC_PINS).map(move |gsi| route(gsi, KVM_IRQCHIP_IOAPIC, gsi));
    let pic = (0..PIC_PINS).map(move |gsi| {
        let chip = if gsi < PIC_CHIP_PINS {
            KVM_IRQCHIP_PIC_MASTER
        } else {
            KVM_IRQCHIP_PIC_SLAVE
        };
        route(gsi, chip, gsi % PIC_CHIP_PINS)
    });
    ioapic.chain(pic)
}

fn msi_route(gsi: Gsi, message: MsiMessage) -> kvm_irq_routing_entry {
    let mut entry = kvm_irq_routing_entry {
        gsi: gsi.raw(),
        type_: KVM_IRQ_ROUTING_MSI,
        ..Default::default()
    };
    entry.u.msi.address_lo = message.address as u32;
    entry.u.msi.address_hi = (message.address >> 32) as u32;
    entry.u.msi.data = message.data;
    entry
}

fn to_kvm_memory_region(
    slot: MemslotId,
    guest_phys_addr: Gpa,
    memory_size: u64,
    userspace_addr: u64,
    flags: MemslotFlags,
) -> kvm_userspace_memory_region {
    let mut kvm_flags = 0;
    if flags.log_dirty_pages {
        kvm_flags |= KVM_MEM_LOG_DIRTY_PAGES;
    }
    if flags.read_only {
        kvm_flags |= KVM_MEM_READONLY;
    }
    kvm_userspace_memory_region {
        // Leaves the upper 16-bit KVM address space ID as 0.
        slot: u32::from(slot.raw()),
        flags: kvm_flags,
        guest_phys_addr: guest_phys_addr.raw(),
        memory_size,
        userspace_addr,
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::collections::BTreeMap;
    use std::ptr::{self, NonNull};
    use std::thread;
    use std::time::{Duration, Instant};

    use kvm_bindings::{KVM_IRQCHIP_IOAPIC, kvm_irqchip};
    use primitive::{GpaRange, Gsi, MemslotId, MsiMessage, VcpuId};
    use rustix::mm::{self, MapFlags, ProtFlags};
    use vmm_sys_util::eventfd::{EFD_NONBLOCK, EventFd};

    use super::{FIRST_MSI_GSI, KvmVm, MemslotFlags};
    use crate::kvm::context::KvmContext;

    pub(crate) struct TestPage {
        ptr: NonNull<u8>,
        len: usize,
    }

    impl TestPage {
        pub(crate) fn alloc_page() -> Self {
            let len = 0x1000;
            // SAFETY: Anonymous private mapping with null address hint and non-zero length.
            let raw = unsafe {
                mm::mmap_anonymous(
                    ptr::null_mut(),
                    len,
                    ProtFlags::READ | ProtFlags::WRITE,
                    MapFlags::PRIVATE,
                )
            }
            .unwrap();
            Self {
                ptr: NonNull::new(raw.cast::<u8>()).unwrap(),
                len,
            }
        }

        pub(crate) fn ptr(&self) -> NonNull<u8> {
            self.ptr
        }

        pub(crate) fn write_bytes(&mut self, bytes: &[u8]) {
            assert!(bytes.len() <= self.len);
            // SAFETY: `self.ptr` points to a valid writable `self.len`-byte mapping.
            unsafe {
                ptr::copy_nonoverlapping(bytes.as_ptr(), self.ptr.as_ptr(), bytes.len());
            }
        }
    }

    impl Drop for TestPage {
        fn drop(&mut self) {
            // SAFETY: `self.ptr` and `self.len` come from `mmap_anonymous` and are unmapped once.
            unsafe {
                mm::munmap(self.ptr.as_ptr().cast(), self.len).unwrap();
            }
        }
    }

    #[test]
    fn create_vm_and_vcpu() {
        let ctx = KvmContext::from_dev_path("/dev/kvm").unwrap();
        let vm = KvmVm::create(&ctx).unwrap().create_irqchip().unwrap();
        let vcpu = vm.create_vcpu(VcpuId::new(0)).unwrap();
        assert_eq!(vcpu.id(), VcpuId::new(0));
    }

    #[test]
    fn memslot_roundtrip_before_and_after_irqchip() {
        let ctx = KvmContext::from_dev_path("/dev/kvm").unwrap();
        let vm = KvmVm::create(&ctx).unwrap();
        let page = TestPage::alloc_page();
        let range = GpaRange::from_start_len(0x1000.into(), 0x1000).unwrap();
        let slot = MemslotId::new(0);

        // SAFETY: `page` remains mapped and valid until `delete_memslot` completes below.
        unsafe { vm.set_memslot(slot, range, page.ptr(), MemslotFlags::default()) }.unwrap();
        vm.delete_memslot(slot).unwrap();

        let vm = vm.create_irqchip().unwrap();
        // SAFETY: `page` remains mapped and valid until `delete_memslot` completes below.
        unsafe { vm.set_memslot(slot, range, page.ptr(), MemslotFlags::default()) }.unwrap();
        vm.delete_memslot(slot).unwrap();
    }

    #[test]
    fn disable_slot_zap_all_succeeds() {
        let ctx = KvmContext::from_dev_path("/dev/kvm").unwrap();
        let vm = KvmVm::create(&ctx).unwrap();
        vm.disable_slot_zap_all().unwrap();
        let vm = vm.create_irqchip().unwrap();
        let vcpu = vm.create_vcpu(VcpuId::new(0)).unwrap();
        assert_eq!(vcpu.id(), VcpuId::new(0));
    }

    #[test]
    fn register_irqfd_succeeds_after_irqchip() {
        let ctx = KvmContext::from_dev_path("/dev/kvm").unwrap();
        let vm = KvmVm::create(&ctx).unwrap().create_irqchip().unwrap();
        let evt = EventFd::new(EFD_NONBLOCK).unwrap();
        vm.register_irqfd(&evt, Gsi::new(4)).unwrap();
    }

    #[test]
    fn setting_msi_routes_leaves_the_interrupt_controllers_wired() {
        /// Enables the local APIC, which ignores interrupts otherwise.
        const APIC_SPURIOUS: usize = 0xf0;
        /// Interrupts the local APIC has accepted, 32 vectors in every 16 bytes.
        const APIC_REQUESTS: usize = 0x200;
        const PIN: Gsi = Gsi::new(4);
        const PULSED_PIN: Gsi = Gsi::new(16);

        let ctx = KvmContext::from_dev_path("/dev/kvm").unwrap();
        let vm = KvmVm::create(&ctx).unwrap().create_irqchip().unwrap();
        let vcpu = vm.create_vcpu(VcpuId::new(0)).unwrap();
        let mut lapic = vcpu.lapic().unwrap();
        lapic.regs[APIC_SPURIOUS + 1] |= 1;
        vcpu.set_lapic(&lapic).unwrap();

        let message = MsiMessage {
            address: 0xfee0_0000,
            data: 0x41,
        };
        vm.set_msi_routes(&BTreeMap::from([(FIRST_MSI_GSI, message)]))
            .unwrap();

        // Have the IOAPIC send vectors 0x34 and 0x35, edge-triggered and unmasked, to local APIC 0.
        let mut chip = kvm_irqchip {
            chip_id: KVM_IRQCHIP_IOAPIC,
            ..Default::default()
        };
        vm.fd.get_irqchip(&mut chip).unwrap();
        // SAFETY: KVM filled in the IOAPIC state, as asked for by `chip_id`.
        let pins = unsafe { &mut chip.chip.ioapic.redirtbl };
        pins[PIN.raw() as usize].bits = 0x34;
        pins[PULSED_PIN.raw() as usize].bits = 0x35;
        vm.fd.set_irqchip(&chip).unwrap();

        let evt = EventFd::new(EFD_NONBLOCK).unwrap();
        vm.register_irqfd(&evt, PIN).unwrap();
        evt.write(1).unwrap();
        let requested = || vcpu.lapic().unwrap().regs[APIC_REQUESTS + 0x10 + 2] as u8;
        let deadline = Instant::now() + Duration::from_secs(5);
        while requested() == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(requested(), 1 << 4);

        vm.pulse_irq(PULSED_PIN).unwrap();
        assert_eq!(requested(), 1 << 4 | 1 << 5);
    }
}
