/// Error returned by a KVM ioctl wrapper, carrying the failing operation as data.
#[derive(Debug, thiserror::Error)]
#[error("{op} failed: {source}")]
pub(crate) struct KvmError {
    pub op: KvmOp,
    #[source]
    pub source: kvm_ioctls::Error,
}

/// Identifies which KVM ioctl failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, displaydoc::Display)]
pub(crate) enum KvmOp {
    /// KVM_GET_SUPPORTED_CPUID
    GetSupportedCpuid,
    /// KVM_CREATE_VM
    CreateVm,
    /// KVM_SET_IDENTITY_MAP_ADDR
    SetIdentityMapAddr,
    /// KVM_SET_TSS_ADDR
    SetTssAddr,
    /// KVM_CREATE_IRQCHIP
    CreateIrqchip,
    /// KVM_CREATE_PIT2
    CreatePit2,
    /// KVM_SET_USER_MEMORY_REGION
    SetUserMemoryRegion,
    /// KVM_ENABLE_CAP
    EnableCap,
    /// KVM_GET_CLOCK
    GetClock,
    /// KVM_SET_CLOCK
    SetClock,
    /// KVM_GET_PIT2
    GetPit2,
    /// KVM_SET_PIT2
    SetPit2,
    /// KVM_GET_IRQCHIP
    GetIrqchip,
    /// KVM_SET_IRQCHIP
    SetIrqchip,
    /// KVM_IRQ_LINE
    SetIrqLine,
    /// KVM_CREATE_VCPU
    CreateVcpu,
    /// KVM_RUN
    Run,
    /// KVM_GET_REGS
    GetRegs,
    /// KVM_SET_REGS
    SetRegs,
    /// KVM_GET_SREGS
    GetSregs,
    /// KVM_SET_SREGS
    SetSregs,
    /// KVM_SET_FPU
    SetFpu,
    /// KVM_GET_XSAVE
    GetXsave,
    /// KVM_GET_XCRS
    GetXcrs,
    /// KVM_GET_DEBUGREGS
    GetDebugRegs,
    /// KVM_GET_LAPIC
    GetLapic,
    /// KVM_SET_LAPIC
    SetLapic,
    /// KVM_GET_MP_STATE
    GetMpState,
    /// KVM_SET_MP_STATE
    SetMpState,
    /// KVM_SET_CPUID2
    SetCpuid2,
    /// KVM_GET_MSRS
    GetMsrs,
    /// KVM_SET_MSRS
    SetMsrs,
    /// KVM_GET_VCPU_EVENTS
    GetVcpuEvents,
    /// KVM_GET_TSC_KHZ
    GetTscKhz,
    /// KVM_KVMCLOCK_CTRL
    KvmclockCtrl,
}

pub(crate) fn kvm_op(op: KvmOp) -> impl FnOnce(kvm_ioctls::Error) -> KvmError {
    move |source| KvmError { op, source }
}
