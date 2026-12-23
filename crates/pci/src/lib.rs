//! PCI Express functions, as the guest sees them: configuration space, BARs and MSI-X.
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

mod bar;
mod config;
mod ecam;
mod express;
mod function;
mod msix;
mod registers;
mod root_bus;
mod root_port;

pub use crate::bar::{Bar, BarIndex, BarWidth};
pub use crate::config::{ClassCode, DeviceId};
pub use crate::ecam::Ecam;
pub use crate::function::Function;
pub use crate::msix::MsixLayout;
pub use crate::root_bus::{BusFullError, BusMismatchError, BusState, RootBus};
