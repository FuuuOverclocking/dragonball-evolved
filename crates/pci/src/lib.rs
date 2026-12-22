//! PCI Express configuration space, as the guest sees it.
//!
//! This crate is pure: it decodes accesses and keeps registers, and has no KVM or OS dependencies.
//! Whatever a register change implies outside of it is for the caller to work out and apply.
//!
//! # Invariants
//!
//! - No guest access can panic, whatever its address, width or value.
//! - A guest write changes only the bits a register declares writable.
//! - Reads have no side effects.
//! - Accesses that no function claims read as all ones and ignore writes.

mod config;
mod ecam;
mod root_bus;

pub use crate::config::{ClassCode, ConfigSpace, DeviceId};
pub use crate::ecam::Ecam;
pub use crate::root_bus::RootBus;
