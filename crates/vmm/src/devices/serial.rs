//! Legacy x86 COM1 (16550A UART) serial port backed by `vm-superio`.

use std::io::{self, Write};

use primitive::{Gsi, PioPort};
use vm_superio::serial::{NoEvents, Serial};
use vm_superio::{Trigger, serial};
use vmm_sys_util::eventfd::EventFd;

/// Base x86 I/O port for COM1.
pub(crate) const COM1_BASE: PioPort = PioPort::new(0x3f8);

/// Number of consecutive I/O ports occupied by a 16550 UART.
pub(crate) const COM1_LEN: u16 = 8;

/// ISA IRQ / GSI line wired to COM1 on x86.
pub(crate) const COM1_GSI: Gsi = Gsi::new(4);

/// Maps an x86 I/O port to a register offset inside COM1 (`0..8`), or `None` if outside `[0x3f8, 0x400)`.
pub(crate) const fn com1_offset(port: PioPort) -> Option<u8> {
    let raw = port.raw();
    let base = COM1_BASE.raw();
    if raw >= base && raw - base < COM1_LEN {
        Some((raw - base) as u8)
    } else {
        None
    }
}

/// Interrupt trigger backed by a KVM `irqfd` `EventFd`.
#[derive(Debug)]
pub(crate) struct IrqfdTrigger(EventFd);

impl Trigger for IrqfdTrigger {
    type E = io::Error;

    fn trigger(&self) -> Result<(), Self::E> {
        self.0.write(1)
    }
}

/// Error returned while handling a guest write to the serial port.
#[derive(Debug, thiserror::Error)]
#[error("serial port I/O error: {0}")]
pub(crate) struct SerialError(#[from] serial::Error<io::Error>);

/// Emulated 16550A serial port with owned `irqfd` trigger and byte sink `W`.
#[derive(Debug)]
pub(crate) struct SerialPort<W: Write> {
    inner: Serial<IrqfdTrigger, NoEvents, W>,
}

impl<W: Write> SerialPort<W> {
    /// Creates a new serial port that signals interrupts via `irq` and writes guest output to `out`.
    pub(crate) fn new(irq: EventFd, out: W) -> Self {
        Self {
            inner: Serial::new(IrqfdTrigger(irq), out),
        }
    }

    /// Reads one UART register at `offset` (`0..8`).
    pub(crate) fn pio_read(&mut self, offset: u8) -> u8 {
        self.inner.read(offset)
    }

    /// Writes `value` to one UART register at `offset` (`0..8`).
    pub(crate) fn pio_write(&mut self, offset: u8, value: u8) -> Result<(), SerialError> {
        self.inner.write(offset, value)?;
        Ok(())
    }

    /// Returns a shared reference to the underlying output sink.
    pub(crate) fn output(&self) -> &W {
        self.inner.writer()
    }

    /// Consumes the serial port and returns its underlying output sink.
    pub(crate) fn into_output(self) -> W {
        self.inner.into_writer()
    }
}

#[cfg(test)]
mod tests {
    use primitive::PioPort;
    use vmm_sys_util::eventfd::{EFD_NONBLOCK, EventFd};

    use super::{SerialPort, com1_offset};

    #[test]
    fn com1_offset_maps_only_com1_range() {
        assert_eq!(com1_offset(PioPort::new(0x3f7)), None);
        assert_eq!(com1_offset(PioPort::new(0x3f8)), Some(0));
        assert_eq!(com1_offset(PioPort::new(0x3fd)), Some(5));
        assert_eq!(com1_offset(PioPort::new(0x3ff)), Some(7));
        assert_eq!(com1_offset(PioPort::new(0x400)), None);
    }

    #[test]
    fn writes_to_thr_appear_in_output() {
        let irq = EventFd::new(EFD_NONBLOCK).unwrap();
        let mut serial = SerialPort::new(irq, Vec::new());

        serial.pio_write(0, b'H').unwrap();
        serial.pio_write(0, b'i').unwrap();
        assert_eq!(serial.output(), b"Hi");
    }

    #[test]
    fn lsr_reports_thr_empty() {
        const LSR_OFFSET: u8 = 5;
        const LSR_THR_EMPTY_BIT: u8 = 1 << 5;

        let irq = EventFd::new(EFD_NONBLOCK).unwrap();
        let mut serial = SerialPort::new(irq, Vec::new());

        let lsr = serial.pio_read(LSR_OFFSET);
        assert_ne!(lsr & LSR_THR_EMPTY_BIT, 0);
    }
}
