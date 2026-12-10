//! Lifecycle typestates, `Owner` wrappers, and unforgeable ZST proof tokens (`docs/lifecycle.md`).

mod proofs;
mod vmm;

pub(crate) use self::vmm::{Guest, OwnedVmm, Vmm};
