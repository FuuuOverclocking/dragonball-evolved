use std::marker::PhantomData;
use std::ptr::NonNull;

use kvm_bindings::{
    KVM_CAP_DISABLE_QUIRKS2, KVM_MEM_LOG_DIRTY_PAGES, KVM_MEM_READONLY, KVM_PIT_SPEAKER_DUMMY,
    KVM_X86_QUIRK_SLOT_ZAP_ALL, kvm_enable_cap, kvm_pit_config, kvm_userspace_memory_region,
};
use kvm_ioctls::VmFd;
use primitive::{Gpa, GpaRange, Gsi, MemslotId, VcpuId};
use vmm_sys_util::eventfd::EventFd;

use crate::arch::x86_64::layout::{KVM_IDENTITY_MAP_START, KVM_TSS_START};
use crate::kvm::context::KvmContext;
use crate::kvm::error::{KvmError, KvmOp, kvm_op};
use crate::kvm::vcpu::KvmVcpu;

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
        Ok(Self {
            fd,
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
        Ok(KvmVcpu::new(id, fd))
    }

    /// Registers an `eventfd` to inject interrupts on `gsi` via the in-kernel IRQCHIP.
    pub(crate) fn register_irqfd(&self, evt: &EventFd, gsi: Gsi) -> Result<(), KvmError> {
        self.fd
            .register_irqfd(evt, gsi.raw())
            .map_err(kvm_op(KvmOp::RegisterIrqfd))
    }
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
    use std::ptr::{NonNull, copy_nonoverlapping, null_mut};

    use primitive::{GpaRange, Gsi, MemslotId, VcpuId};
    use rustix::mm::{MapFlags, ProtFlags, mmap_anonymous, munmap};
    use vmm_sys_util::eventfd::{EFD_NONBLOCK, EventFd};

    use super::{KvmVm, MemslotFlags};
    use crate::kvm::context::KvmContext;

    pub(in crate::kvm) struct TestPage {
        ptr: NonNull<u8>,
        len: usize,
    }

    impl TestPage {
        pub(in crate::kvm) fn alloc_page() -> Self {
            let len = 0x1000;
            // SAFETY: Anonymous private mapping with null address hint and non-zero length.
            let raw = unsafe {
                mmap_anonymous(
                    null_mut(),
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

        pub(in crate::kvm) fn ptr(&self) -> NonNull<u8> {
            self.ptr
        }

        pub(in crate::kvm) fn write_bytes(&mut self, bytes: &[u8]) {
            assert!(bytes.len() <= self.len);
            // SAFETY: `self.ptr` points to a valid writable `self.len`-byte mapping.
            unsafe {
                copy_nonoverlapping(bytes.as_ptr(), self.ptr.as_ptr(), bytes.len());
            }
        }
    }

    impl Drop for TestPage {
        fn drop(&mut self) {
            // SAFETY: `self.ptr` and `self.len` come from `mmap_anonymous` and are unmapped once.
            unsafe {
                munmap(self.ptr.as_ptr().cast(), self.len).unwrap();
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
}
