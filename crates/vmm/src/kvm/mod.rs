//! Exclusive KVM device and fd owners.
//!
//! Only modules inside `kvm/` may `use kvm_ioctls`. Other `vmm` modules may construct
//! `kvm_bindings` register structs, but must submit them through [`KvmVm`] or [`KvmVcpu`].

mod capability;
mod context;
mod error;
mod frozen;
mod kick;
mod vcpu;
mod vm;

pub use self::context::KvmContext;
pub(crate) use self::error::KvmError;
#[cfg(test)]
pub(crate) use self::frozen::KVM_PIT_FLAGS_HPET_LEGACY;
pub(crate) use self::frozen::{FrozenKvmState, FrozenVcpuState, FrozenVmState};
pub(crate) use self::kick::{BoundVcpu, KickError, KickSignal, VcpuKicker};
pub(crate) use self::vcpu::{KvmVcpu, VcpuExit};
pub(crate) use self::vm::{KvmVm, MemslotFlags, NoIrqchip};
