//! The ioctls that `vmm` uses. `kvm-bindings` is only here for the sizes that are part of them.

use kvm_bindings::*;
use vmm_sys_util::ioctl::{_IOC_NONE, _IOC_READ, _IOC_WRITE, ioctl_expr};

/// What a vCPU thread does with its vCPU: run it, stop and start its clock, and capture its state.
///
/// The filter compares one after the other, so the most frequent one is first.
pub(crate) const BY_VCPU: [u32; 15] = [
    io(0x80),                     // KVM_RUN
    iowr::<kvm_msrs>(0x88),       // KVM_GET_MSRS
    iow::<kvm_msrs>(0x89),        // KVM_SET_MSRS
    iow::<kvm_device_attr>(0xe2), // KVM_GET_DEVICE_ATTR
    iow::<kvm_device_attr>(0xe1), // KVM_SET_DEVICE_ATTR
    ior::<kvm_mp_state>(0x98),    // KVM_GET_MP_STATE
    ior::<kvm_regs>(0x81),        // KVM_GET_REGS
    ior::<kvm_sregs>(0x83),       // KVM_GET_SREGS
    iow::<kvm_one_reg>(0xab),     // KVM_GET_ONE_REG
    ior::<kvm_xsave>(0xcf),       // KVM_GET_XSAVE2
    ior::<kvm_xcrs>(0xa6),        // KVM_GET_XCRS
    ior::<kvm_debugregs>(0xa1),   // KVM_GET_DEBUGREGS
    ior::<kvm_lapic_state>(0x8e), // KVM_GET_LAPIC
    ior::<kvm_vcpu_events>(0x9f), // KVM_GET_VCPU_EVENTS
    io(0xa3),                     // KVM_GET_TSC_KHZ
];

/// What `vmm-main` does to build, restore, pause, capture and run a VM, except for what is in
/// [`BY_VCPU`] already.
pub(crate) const BY_VMM_MAIN: [u32; 31] = [
    // The devices signal interrupts all the time.
    iow::<kvm_irq_level>(0x61), // KVM_IRQ_LINE
    io(0x01),                   // KVM_CREATE_VM
    io(0x03),                   // KVM_CHECK_EXTENSION
    io(0x04),                   // KVM_GET_VCPU_MMAP_SIZE
    // The VM.
    iow::<kvm_enable_cap>(0xa3),              // KVM_ENABLE_CAP
    io(0x47),                                 // KVM_SET_TSS_ADDR
    iow::<u64>(0x48),                         // KVM_SET_IDENTITY_MAP_ADDR
    iow::<kvm_userspace_memory_region>(0x46), // KVM_SET_USER_MEMORY_REGION
    io(0x60),                                 // KVM_CREATE_IRQCHIP
    iowr::<kvm_irqchip>(0x62),                // KVM_GET_IRQCHIP
    ior::<kvm_irqchip>(0x63),                 // KVM_SET_IRQCHIP
    iow::<kvm_irq_routing>(0x6a),             // KVM_SET_GSI_ROUTING
    iow::<kvm_irqfd>(0x76),                   // KVM_IRQFD
    iow::<kvm_ioeventfd>(0x79),               // KVM_IOEVENTFD
    iow::<kvm_pit_config>(0x77),              // KVM_CREATE_PIT2
    ior::<kvm_pit_state2>(0x9f),              // KVM_GET_PIT2
    iow::<kvm_pit_state2>(0xa0),              // KVM_SET_PIT2
    ior::<kvm_clock_data>(0x7c),              // KVM_GET_CLOCK
    iow::<kvm_clock_data>(0x7b),              // KVM_SET_CLOCK
    // Its vCPUs, before they have threads.
    io(0x41),                     // KVM_CREATE_VCPU
    iow::<kvm_cpuid2>(0x90),      // KVM_SET_CPUID2
    iow::<kvm_mp_state>(0x99),    // KVM_SET_MP_STATE
    iow::<kvm_regs>(0x82),        // KVM_SET_REGS
    iow::<kvm_sregs>(0x84),       // KVM_SET_SREGS
    iow::<kvm_fpu>(0x8d),         // KVM_SET_FPU
    iow::<kvm_one_reg>(0xac),     // KVM_SET_ONE_REG
    iow::<kvm_xsave>(0xa5),       // KVM_SET_XSAVE
    iow::<kvm_xcrs>(0xa7),        // KVM_SET_XCRS
    iow::<kvm_debugregs>(0xa2),   // KVM_SET_DEBUGREGS
    iow::<kvm_lapic_state>(0x8f), // KVM_SET_LAPIC
    iow::<kvm_vcpu_events>(0xa0), // KVM_SET_VCPU_EVENTS
];

const fn io(number: u32) -> u32 {
    code(_IOC_NONE, number, 0)
}

const fn ior<T>(number: u32) -> u32 {
    code(_IOC_READ, number, size_of::<T>())
}

const fn iow<T>(number: u32) -> u32 {
    code(_IOC_WRITE, number, size_of::<T>())
}

const fn iowr<T>(number: u32) -> u32 {
    code(_IOC_READ | _IOC_WRITE, number, size_of::<T>())
}

/// Returns the code, which has 32 bits even though libraries pass it in a `long`.
const fn code(direction: u32, number: u32, size: usize) -> u32 {
    ioctl_expr(direction, KVMIO, number, size as u32) as u32
}
