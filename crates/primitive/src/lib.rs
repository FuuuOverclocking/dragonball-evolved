//! Strongly-typed hardware coordinates, resource IDs, and immutable replayable ledgers.
//!
//! # Invariants
//!
//! - Separate address and ID spaces (`Gpa`, `PioPort`, `Gsi`, `MemslotId`, `VcpuId`) are distinct
//!   types with no implicit conversions or arithmetic operators across spaces.
//! - [`AddrRange`] is a closed, non-empty interval `[start, last]` whose length fits in `u64`.
//! - [`RangeLedger`] and [`IdLedger`] are immutable value types: every mutation returns a new
//!   ledger, existing ranges never overlap, and [`RangeLedger::replay`] / [`IdLedger::replay`]
//!   reconstruct the identical ledger from recorded entries in any order.

mod address;
mod gpa;
mod id;
mod id_ledger;
mod irq;
mod pio;
mod range;
mod range_ledger;

pub use crate::address::Address;
pub use crate::gpa::Gpa;
pub use crate::id::{MemslotId, VcpuId};
pub use crate::id_ledger::{Id, IdLedger, IdLedgerError};
pub use crate::irq::Gsi;
pub use crate::pio::PioPort;
pub use crate::range::{AddrRange, GpaRange, InvalidAddrRangeError, PioRange};
pub use crate::range_ledger::{RangeLedger, RangeLedgerError};
