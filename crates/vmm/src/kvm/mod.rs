//! Exclusive KVM device and fd owners.
//!
//! Only modules inside `kvm/` may `use kvm_ioctls`. Other `vmm` modules may construct
//! `kvm_bindings` register structs, but must submit them through [`KvmVm`] or [`KvmVcpu`].
//!
//! Every ioctl has to be allowed in `threads`, for the threads that use it.

mod capability;
mod clock;
#[cfg(test)]
mod clock_tests;
mod context;
#[cfg(test)]
mod convergence_tests;
mod error;
mod kick;
mod state;
mod vcpu;
mod vm;

pub(crate) use self::clock::{FrozenClock, FrozenTsc, PausedCycles};
pub use self::context::KvmContext;
pub(crate) use self::error::KvmError;
pub(crate) use self::kick::{KickSignal, VcpuKicker};
pub(crate) use self::state::{Raw, StateError, VcpuState, VmState};
#[cfg(test)]
pub(crate) use self::vcpu::tests::setup_real_mode_vcpu;
pub(crate) use self::vcpu::{KvmVcpu, VcpuExit};
#[cfg(test)]
pub(crate) use self::vm::NoIrqchip;
pub(crate) use self::vm::{FIRST_MSI_GSI, KvmVm, LAST_MSI_GSI, MemslotFlags};
