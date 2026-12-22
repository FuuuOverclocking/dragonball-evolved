use primitive::{Bdf, DevFn, Gpa, GpaRange};

/// Address bits below the bus number: 5 for the device, 3 for the function, 12 for the register.
const BUS_SHIFT: u32 = 20;
const DEVFN_SHIFT: u32 = 12;

/// Memory window through which the guest reaches the configuration space of buses
/// `0..=last_bus` (PCI Express Base Specification 7.2.2, "Enhanced Configuration Access Mechanism").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ecam {
    base: Gpa,
    last_bus: u8,
}

impl Ecam {
    /// Returns `None` if `base` is not aligned to the window size, rounded up to a power of two,
    /// or if the window does not fit in the address space.
    pub const fn new(base: Gpa, last_bus: u8) -> Option<Self> {
        let align = (last_bus as u64 + 1).next_power_of_two() << BUS_SHIFT;
        // An aligned base leaves room for `align` bytes, which is at least the window size.
        if base.raw() & (align - 1) == 0 {
            Some(Self { base, last_bus })
        } else {
            None
        }
    }

    /// Returns the highest bus number the window covers.
    pub const fn last_bus(&self) -> u8 {
        self.last_bus
    }

    /// Returns the addresses the window covers.
    pub fn range(&self) -> GpaRange {
        let len = (u64::from(self.last_bus) + 1) << BUS_SHIFT;
        GpaRange::from_start_len(self.base, len).expect("the window fits by construction")
    }

    /// Returns the function and the register offset at `addr`, or `None` outside the window.
    pub fn decode(&self, addr: Gpa) -> Option<(Bdf, u16)> {
        let offset = addr.raw().checked_sub(self.base.raw())?;
        let bus = u8::try_from(offset >> BUS_SHIFT).ok()?;
        if bus > self.last_bus {
            return None;
        }
        let devfn = DevFn::from_raw((offset >> DEVFN_SHIFT) as u8);
        let register = (offset & ((1 << DEVFN_SHIFT) - 1)) as u16;
        Some((Bdf { bus, devfn }, register))
    }
}

#[cfg(test)]
mod tests {
    use primitive::{Bdf, DevFn};

    use super::Ecam;

    #[test]
    fn decodes_the_corners_of_the_window() {
        let ecam = Ecam::new(0xe000_0000.into(), 1).unwrap();
        let bdf = |bus, device, function| Bdf {
            bus,
            devfn: DevFn::new(device, function).unwrap(),
        };

        assert_eq!(ecam.range().len(), 2 << 20);
        assert_eq!(ecam.decode(0xdfff_ffff.into()), None);
        assert_eq!(ecam.decode(0xe000_0000.into()), Some((bdf(0, 0, 0), 0)));
        assert_eq!(ecam.decode(0xe001_a104.into()), Some((bdf(0, 3, 2), 0x104)));
        assert_eq!(
            ecam.decode(0xe01f_ffff.into()),
            Some((bdf(1, 31, 7), 0xfff))
        );
        assert_eq!(ecam.decode(0xe020_0000.into()), None);
    }

    #[test]
    fn the_base_must_be_aligned_to_the_window() {
        assert!(Ecam::new(0xe010_0000.into(), 0).is_some());
        assert!(Ecam::new(0xe010_0000.into(), 1).is_none());
        assert!(Ecam::new(0xe010_0000.into(), 2).is_none());
        assert!(Ecam::new(0xe000_0000.into(), 255).is_some());
    }
}

#[cfg(kani)]
mod proofs {
    use primitive::Gpa;

    use super::{BUS_SHIFT, DEVFN_SHIFT, Ecam};

    fn any_ecam() -> Ecam {
        let ecam = Ecam::new(Gpa::new(kani::any()), kani::any());
        kani::assume(ecam.is_some());
        ecam.unwrap()
    }

    #[kani::proof]
    fn decodes_exactly_the_window_and_loses_nothing() {
        let ecam = any_ecam();
        let addr = Gpa::new(kani::any());
        let decoded = ecam.decode(addr);
        assert_eq!(decoded.is_some(), ecam.range().contains(addr));
        if let Some((bdf, register)) = decoded {
            let offset = u64::from(bdf.bus) << BUS_SHIFT
                | u64::from(bdf.devfn.raw()) << DEVFN_SHIFT
                | u64::from(register);
            assert_eq!(ecam.range().start().raw() + offset, addr.raw());
            assert!(register < 4096);
        }
    }
}
