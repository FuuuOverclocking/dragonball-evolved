use kvm_ioctls::Cap;

/// Baseline KVM capabilities checked at process startup so missing host support fails fast.
pub(crate) const REQUIRED_CAPS: &[Cap] = &[
    // VM address space, in-kernel PIC/IOAPIC/LAPIC, PIT2, and real-mode setup.
    Cap::Irqchip,
    Cap::UserMemory,
    Cap::SetTssAddr,
    Cap::SetIdentityMapAddr,
    Cap::Pit2,
    Cap::PitState2,
    // Eventfd fast paths, MSI-X / GSI routing, and immediate vCPU exit for quiesce.
    Cap::Ioeventfd,
    Cap::IoeventfdNoLength,
    Cap::Irqfd,
    Cap::IrqRouting,
    Cap::SignalMsi,
    Cap::ImmediateExit,
    // CPUID, timers, clock, and vCPU register state required for boot and snapshots.
    Cap::ExtCpuid,
    Cap::TscDeadlineTimer,
    Cap::AdjustClock,
    Cap::VcpuEvents,
    Cap::Debugregs,
    Cap::Xsave,
    Cap::Xcrs,
    Cap::MpState,
];
