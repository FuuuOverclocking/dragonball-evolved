use serde::{Deserialize, Serialize};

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
