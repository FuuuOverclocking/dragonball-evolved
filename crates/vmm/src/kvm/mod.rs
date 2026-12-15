//! Exclusive KVM device and fd owners.
//!
//! Only modules inside `kvm/` may `use kvm_ioctls`. Other `vmm` modules may construct
//! `kvm_bindings` register structs, but must submit them through [`KvmVm`] or [`KvmVcpu`].

mod capability;
#[cfg(test)]
mod clock_tests;
mod context;
#[cfg(test)]
mod convergence_tests;
mod error;
mod kick;
mod vcpu;
mod vm;

pub use self::context::KvmContext;
#[allow(
    unused_imports,
    reason = "wired into machine/ and vcpu/ in upcoming work"
)]
pub(crate) use self::error::{KvmError, KvmOp};
#[allow(
    unused_imports,
    reason = "wired into machine/ and vcpu/ in upcoming work"
)]
pub(crate) use self::kick::{BoundVcpu, KickError, KickSignal, VcpuKicker};
#[cfg(test)]
pub(crate) use self::vcpu::tests::setup_real_mode_vcpu;
#[allow(
    unused_imports,
    reason = "wired into machine/ and vcpu/ in upcoming work"
)]
pub(crate) use self::vcpu::{KvmVcpu, VcpuExit};
#[allow(
    unused_imports,
    reason = "wired into machine/ and vcpu/ in upcoming work"
)]
pub(crate) use self::vm::{IrqchipReady, KvmVm, MemslotFlags, NoIrqchip};
