use serde::{Deserialize, Serialize};

/// x86 I/O port address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PioPort(u16);

impl PioPort {
    /// Creates a port address from a raw integer.
    pub const fn new(raw: u16) -> Self {
        Self(raw)
    }

    /// Returns the underlying integer value.
    pub const fn raw(self) -> u16 {
        self.0
    }

    /// Adds a port offset, returning `None` if it overflows `u16`.
    pub const fn checked_add(self, offset: u64) -> Option<Self> {
        if offset > u16::MAX as u64 {
            return None;
        }
        match self.0.checked_add(offset as u16) {
            Some(raw) => Some(Self(raw)),
            None => None,
        }
    }
}
