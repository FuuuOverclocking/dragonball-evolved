//! Strongly-typed hardware coordinates, resource IDs, power-of-two granularities, and immutable
//! replayable ledgers.
//!
//! # Invariants
//!
//! - Separate address and ID spaces (`Gpa`, `PioPort`, `Gsi`, `DevFn`, `MemslotId`, `VcpuId`, `RegionId`,
//!   `BackingId`) are distinct types with no implicit conversions or arithmetic operators across
//!   spaces.
//! - [`Pow2`] guarantees a non-zero power-of-two size or alignment at construction and
//!   deserialization time.
//! - [`AddrRange`] is a closed, non-empty interval `[start, last]` whose length fits in `u64`.
//! - [`RangeLedger`] and [`IdLedger`] are immutable value types: every mutation returns a new
//!   ledger, existing ranges never overlap, and [`RangeLedger::replay`] / [`IdLedger::replay`]
//!   reconstruct the identical ledger from recorded entries in any order.

mod address;
mod blob;
mod gpa;
mod id;
mod id_ledger;
mod irq;
mod pci;
mod pio;
mod pow2;
mod range;
mod range_ledger;

pub use crate::address::Address;
pub use crate::blob::Blob;
pub use crate::gpa::Gpa;
pub use crate::id::{BackingId, MemslotId, RegionId, VcpuId};
pub use crate::id_ledger::{Id, IdLedger, IdLedgerError};
pub use crate::irq::{Gsi, MsiMessage};
pub use crate::pci::{Bdf, DevFn, FunctionPath};
pub use crate::pio::PioPort;
pub use crate::pow2::{InvalidPow2Error, Pow2};
pub use crate::range::{AddrRange, GpaRange, InvalidAddrRangeError, PioRange};
pub use crate::range_ledger::{RangeLedger, RangeLedgerError};
