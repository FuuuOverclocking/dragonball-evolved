use serde::{Deserialize, Serialize};

/// Global System Interrupt identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Gsi(u32);

impl Gsi {
    /// Creates a GSI from a raw integer.
    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    /// Returns the underlying integer value.
    pub const fn raw(self) -> u32 {
        self.0
    }
}
