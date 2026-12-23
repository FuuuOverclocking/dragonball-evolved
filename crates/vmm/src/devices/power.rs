//! What ACPI gives the guest to power off with: the sleep registers, to do it, and the power button,
//! which asks for it. Neither has any state.

use primitive::{Gsi, PioPort};

/// Takes a sleep state and enters it.
pub(crate) const SLEEP_CONTROL_PORT: PioPort = PioPort::new(0x600);

/// Tells whether the machine woke up, which it never does. Guests insist on having it.
pub(crate) const SLEEP_STATUS_PORT: PioPort = PioPort::new(0x601);

/// What the guest calls the soft-off state in the sleep control register.
pub(crate) const S5_SLEEP_TYPE: u8 = 5;

/// Interrupts the guest when the power button is pressed. The first pin of the IOAPIC that no ISA
/// device has a claim on.
pub(crate) const POWER_BUTTON_GSI: Gsi = Gsi::new(16);

const SLEEP_TYPE_SHIFT: u8 = 2;
const SLEEP_TYPE_MASK: u8 = 0b111;
const SLEEP_ENABLE: u8 = 1 << 5;

/// Signal returned when the guest powers off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SoftOff;

/// Reads from a sleep register.
pub(crate) const fn read(_port: PioPort) -> u8 {
    0
}

/// Writes `value` to a sleep register. Returns `Some` iff that enters the soft-off state.
pub(crate) const fn write(port: PioPort, value: u8) -> Option<SoftOff> {
    let sleep_type = value >> SLEEP_TYPE_SHIFT & SLEEP_TYPE_MASK;
    if port.raw() == SLEEP_CONTROL_PORT.raw()
        && value & SLEEP_ENABLE != 0
        && sleep_type == S5_SLEEP_TYPE
    {
        Some(SoftOff)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{SLEEP_CONTROL_PORT, SLEEP_STATUS_PORT, SoftOff, write};

    #[test]
    fn only_entering_s5_powers_off() {
        for value in 0..=u8::MAX {
            // The other bits are reserved or ignored.
            let enters_s5 = value & 0b11_1100 == 0b11_0100;
            let expected = enters_s5.then_some(SoftOff);
            assert_eq!(write(SLEEP_CONTROL_PORT, value), expected, "{value:#x}");
            assert_eq!(write(SLEEP_STATUS_PORT, value), None);
        }
    }
}
