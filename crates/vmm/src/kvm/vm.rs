use std::ptr::NonNull;

use kvm_bindings::{
    KVM_MEM_LOG_DIRTY_PAGES, KVM_MEM_READONLY, KVM_PIT_SPEAKER_DUMMY, kvm_pit_config,
    kvm_userspace_memory_region,
};
use kvm_ioctls::VmFd;
use primitive::{Gpa, GpaRange, MemslotId, VcpuId};

use crate::arch::x86_64::layout::{KVM_IDENTITY_MAP_START, KVM_TSS_START};
use crate::kvm::context::KvmContext;
use crate::kvm::error::{KvmError, KvmOp, kvm_op};
use crate::kvm::vcpu::KvmVcpu;

/// Exclusive owner of a KVM VM file descriptor.
pub(crate) struct KvmVm {
    fd: VmFd,
}

/// Flags applied to a KVM memory slot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct MemslotFlags {
    pub log_dirty_pages: bool,
    pub read_only: bool,
}

impl KvmVm {
    /// Creates the VM and performs every setup step KVM requires before the first vCPU, in order:
    /// identity map address, TSS address, in-kernel IRQCHIP, then PIT2 (`KVM_PIT_SPEAKER_DUMMY`).
    pub(crate) fn create(ctx: &KvmContext) -> Result<Self, KvmError> {
        let fd = ctx.fd.create_vm().map_err(kvm_op(KvmOp::CreateVm))?;
        fd.set_identity_map_address(KVM_IDENTITY_MAP_START.raw())
            .map_err(kvm_op(KvmOp::SetIdentityMapAddr))?;
        let tss_addr = usize::try_from(KVM_TSS_START.raw()).expect("TSS address fits in usize");
        fd.set_tss_address(tss_addr)
            .map_err(kvm_op(KvmOp::SetTssAddr))?;
        fd.create_irq_chip().map_err(kvm_op(KvmOp::CreateIrqchip))?;
        fd.create_pit2(kvm_pit_config {
            flags: KVM_PIT_SPEAKER_DUMMY,
            ..Default::default()
        })
        .map_err(kvm_op(KvmOp::CreatePit2))?;
        Ok(Self { fd })
    }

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
        let region = to_kvm_memory_region(slot, Gpa::new(0), 0, 0, MemslotFlags::default());
        // SAFETY: `memory_size == 0` deletes the slot and references no userspace memory.
        unsafe { self.fd.set_user_memory_region(region) }
            .map_err(kvm_op(KvmOp::SetUserMemoryRegion))
    }

    /// Creates a vCPU belonging to this VM.
    pub(crate) fn create_vcpu(&self, id: VcpuId) -> Result<KvmVcpu, KvmError> {
        let fd = self
            .fd
            .create_vcpu(u64::from(id.raw()))
            .map_err(kvm_op(KvmOp::CreateVcpu))?;
        Ok(KvmVcpu::new(id, fd))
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

    use primitive::{Gpa, GpaRange, MemslotId, VcpuId};
    use rustix::mm::{MapFlags, ProtFlags, mmap_anonymous, munmap};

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
        let vm = KvmVm::create(&ctx).unwrap();
        let vcpu = vm.create_vcpu(VcpuId::new(0)).unwrap();
        assert_eq!(vcpu.id(), VcpuId::new(0));
    }

    #[test]
    fn memslot_set_and_delete_roundtrip() {
        let ctx = KvmContext::from_dev_path("/dev/kvm").unwrap();
        let vm = KvmVm::create(&ctx).unwrap();
        let page = TestPage::alloc_page();
        let range = GpaRange::from_start_len(Gpa::new(0x1000), 0x1000).unwrap();
        let slot = MemslotId::new(0);

        // SAFETY: `page` remains mapped and valid until `delete_memslot` completes below.
        unsafe { vm.set_memslot(slot, range, page.ptr(), MemslotFlags::default()) }.unwrap();
        vm.delete_memslot(slot).unwrap();
    }
}
