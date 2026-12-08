//! Pure decision core for the guest memory subsystem.

mod id;
mod pow2;

pub use crate::id::{BackingId, RegionId};
pub use crate::pow2::{InvalidPow2Error, Pow2};
