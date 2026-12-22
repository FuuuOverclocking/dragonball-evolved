use core::fmt::{self, Display, Formatter};

use serde::{Deserialize, Serialize};

/// Device and function number of a PCI function on its bus.
///
/// Ordered the way a bus is enumerated: by device, then by function.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DevFn(u8);

impl DevFn {
    /// Returns `None` unless `device < 32` and `function < 8`.
    pub const fn new(device: u8, function: u8) -> Option<Self> {
        if device < 32 && function < 8 {
            Some(Self(device << 3 | function))
        } else {
            None
        }
    }

    /// Splits `raw` the way requester IDs and ECAM addresses encode it: device in bits 7:3,
    /// function in bits 2:0.
    pub const fn from_raw(raw: u8) -> Self {
        Self(raw)
    }

    /// Returns the encoded value that [`Self::from_raw`] takes.
    pub const fn raw(self) -> u8 {
        self.0
    }

    /// Returns the device number (`0..32`).
    pub const fn device(self) -> u8 {
        self.0 >> 3
    }

    /// Returns the function number (`0..8`).
    pub const fn function(self) -> u8 {
        self.0 & 7
    }
}

impl Display for DevFn {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{:02x}.{}", self.device(), self.function())
    }
}

/// Which PCI function it is: the way to it from the root bus.
///
/// The VMM decides on this, and it never changes. The guest numbers the buses behind ports as it
/// likes, so where it finds the function is a [`Bdf`]. There are no switches, so there is at most
/// one port on the way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct FunctionPath {
    port: Option<DevFn>,
    devfn: DevFn,
}

impl FunctionPath {
    /// Returns the path of the function at `devfn` of the root bus.
    pub const fn on_root_bus(devfn: DevFn) -> Self {
        Self { port: None, devfn }
    }

    /// Returns the path of the function at `devfn` of the bus behind `port`.
    pub const fn behind_port(port: DevFn, devfn: DevFn) -> Self {
        Self {
            port: Some(port),
            devfn,
        }
    }

    /// Returns where the port on the way is on the root bus, if there is one.
    pub const fn port(self) -> Option<DevFn> {
        self.port
    }

    /// Returns where the function is on its bus.
    pub const fn devfn(self) -> DevFn {
        self.devfn
    }
}

impl Display for FunctionPath {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        if let Some(port) = self.port {
            write!(f, "{port}/")?;
        }
        write!(f, "{}", self.devfn)
    }
}

/// Where the guest currently finds a PCI function within a segment.
///
/// The guest assigns bus numbers, so this is not the identity of a function: it only serves to
/// decode accesses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Bdf {
    pub bus: u8,
    pub devfn: DevFn,
}

impl Display for Bdf {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{:02x}:{}", self.bus, self.devfn)
    }
}

#[cfg(test)]
mod tests {
    use super::{Bdf, DevFn, FunctionPath};

    #[test]
    fn devfn_rejects_numbers_that_do_not_fit_and_prints_like_lspci() {
        assert!(DevFn::new(32, 0).is_none());
        assert!(DevFn::new(0, 8).is_none());

        let devfn = DevFn::new(31, 7).unwrap();
        assert_eq!(devfn.raw(), 0xff);
        assert_eq!(Bdf { bus: 0x0a, devfn }.to_string(), "0a:1f.7");
    }

    #[test]
    fn a_path_names_the_port_on_the_way() {
        let [port, devfn] = [2, 0].map(|device| DevFn::new(device, 0).unwrap());
        let path = FunctionPath::on_root_bus(port);
        assert_eq!((path.port(), path.to_string()), (None, "02.0".into()));
        let path = FunctionPath::behind_port(port, devfn);
        assert_eq!((path.port(), path.devfn()), (Some(port), devfn));
        assert_eq!(path.to_string(), "02.0/00.0");
    }
}

#[cfg(kani)]
mod proofs {
    use super::DevFn;

    #[kani::proof]
    fn devfn_encoding_is_a_bijection() {
        let raw: u8 = kani::any();
        let devfn = DevFn::from_raw(raw);
        assert_eq!(devfn.raw(), raw);
        assert!(DevFn::new(devfn.device(), devfn.function()) == Some(devfn));
    }
}
