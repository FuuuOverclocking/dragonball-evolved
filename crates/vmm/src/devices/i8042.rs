//! Minimal reset-only i8042 keyboard controller (`0x60` / `0x64`) for x86 guest reboot (`reboot=k`).

use primitive::PioPort;

/// i8042 data port (`0x60`).
pub(crate) const I8042_DATA_PORT: PioPort = PioPort::new(0x60);

/// i8042 status (read) / command (write) port (`0x64`).
pub(crate) const I8042_COMMAND_PORT: PioPort = PioPort::new(0x64);

/// Command byte written to [`I8042_COMMAND_PORT`] to pulse the CPU reset line.
const CMD_CPU_RESET: u8 = 0xfe;

/// Signal returned when the guest writes the CPU reset command to the i8042 controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CpuReset;

/// Reads from an i8042 port.
///
/// Always returns `0`: status bit 1 (input buffer full) is clear so Linux's `kb_wait` loop
/// proceeds immediately, and bit 0 (output buffer full) is clear.
pub(crate) const fn read(_port: PioPort) -> u8 {
    0
}

/// Writes `value` to an i8042 port, returning `Some(CpuReset)` iff `0xfe` is written to `0x64`.
pub(crate) const fn write(port: PioPort, value: u8) -> Option<CpuReset> {
    if port.raw() == I8042_COMMAND_PORT.raw() && value == CMD_CPU_RESET {
        Some(CpuReset)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{CpuReset, I8042_COMMAND_PORT, I8042_DATA_PORT, read, write};

    #[test]
    fn read_reports_ready_empty_status() {
        assert_eq!(read(I8042_DATA_PORT), 0);
        assert_eq!(read(I8042_COMMAND_PORT), 0);
    }

    #[test]
    fn write_fe_to_command_port_triggers_cpu_reset_only() {
        assert_eq!(write(I8042_COMMAND_PORT, 0xfe), Some(CpuReset));
        assert_eq!(write(I8042_COMMAND_PORT, 0x00), None);
        assert_eq!(write(I8042_DATA_PORT, 0xfe), None);
    }
}
