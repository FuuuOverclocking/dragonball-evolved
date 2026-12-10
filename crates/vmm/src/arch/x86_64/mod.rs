//! x86-64 platform layout, PVH direct kernel boot, MP table, CPUID/registers, and legacy ISA.

pub(crate) mod boot;
pub(crate) mod cpuid;
pub(crate) mod layout;
pub(crate) mod legacy;
pub(crate) mod mptable;
pub(crate) mod regs;
