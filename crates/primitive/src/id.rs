use serde::{Deserialize, Serialize};

/// KVM memory slot identifier (low 16 bits of KVM `slot`; address space ID is applied by `vmm::kvm`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MemslotId(u16);

impl MemslotId {
    /// Creates a memory slot ID from a raw integer.
    pub const fn new(raw: u16) -> Self {
        Self(raw)
    }

    /// Returns the underlying integer value.
    pub const fn raw(self) -> u16 {
        self.0
    }
}

/// Virtual CPU identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct VcpuId(u32);

impl VcpuId {
    /// Creates a vCPU ID from a raw integer.
    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    /// Returns the underlying integer value.
    pub const fn raw(self) -> u32 {
        self.0
    }
}

/// Unique identifier for a host-placed guest memory region.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RegionId(u32);

impl RegionId {
    /// Creates a region identifier from a raw integer.
    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    /// Returns the underlying integer value.
    pub const fn raw(self) -> u32 {
        self.0
    }
}

/// Unique identifier for a host memory backing object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BackingId(u32);

impl BackingId {
    /// Creates a backing identifier from a raw integer.
    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    /// Returns the underlying integer value.
    pub const fn raw(self) -> u32 {
        self.0
    }
}
