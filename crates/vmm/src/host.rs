//! Facts observed from the host that a machine must fit.

use memory::host_page_size;
use primitive::Pow2;

/// Facts observed from this host that every [`MachineSpec`](crate::machine::MachineSpec) is
/// checked against.
///
/// Only host-dependent facts belong here. Limits the VMM imposes itself, such as the number of
/// vCPUs the xAPIC MADT can describe, stay constants of the architecture code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HostCapabilities {
    /// Page size of the memory backing guest RAM.
    pub page_size: Pow2,
}

impl HostCapabilities {
    /// Collects the facts once; afterwards they are plain data.
    pub(crate) fn probe() -> Self {
        Self {
            page_size: host_page_size(),
        }
    }
}
