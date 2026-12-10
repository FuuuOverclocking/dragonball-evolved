//! Legacy x86-64 ISA peripherals owned exclusively by `vmm-main`:
//! - 16550A UART `ttyS0` (`0x3f8..=0x3ff`, GSI 4) via `vm-superio`
//! - `i8042` reset command (`0x64 <- 0xfe`)
//! - PCI reset control (`0xcf9`)
//! - Minimal CMOS/RTC index/data stub (`0x70`/`0x71`) so Linux RTC probes never spin on UIP
//!
//! All device methods are pure with respect to KVM and host I/O: they return [`LegacyEffect`]
//! describing any IRQ pulse, TX bytes, or guest reboot signal for `Machine` to execute.

use std::cell::Cell;
use std::collections::VecDeque;
use std::convert::Infallible;
use std::rc::Rc;

use primitive::{Gsi, PioPort};
use vm_superio::serial::NoEvents;
use vm_superio::{Serial, Trigger};

pub(crate) const SERIAL_COM1_BASE: u16 = 0x3f8;
pub(crate) const SERIAL_COM1_END: u16 = 0x3ff;
pub(crate) const SERIAL_COM1_GSI: Gsi = Gsi::new(4);

const I8042_DATA_PORT: u16 = 0x60;
const I8042_CMD_PORT: u16 = 0x64;
const I8042_CMD_CPU_RESET: u8 = 0xfe;

const CMOS_INDEX_PORT: u16 = 0x70;
const CMOS_DATA_PORT: u16 = 0x71;
const CMOS_REG_STATUS_A: u8 = 0x0a;
const CMOS_REG_STATUS_D: u8 = 0x0d;
const CMOS_STATUS_D_VRT: u8 = 0x80;

const PCI_RESET_PORT: u16 = 0xcf9;
const PCI_RESET_CPU_BIT: u8 = 0x04;

/// Upper bound for host-to-guest serial RX bytes staged in front of the 64-byte 16550A FIFO.
const MAX_PENDING_SERIAL_RX: usize = 4096;

/// Pure effect emitted by legacy ISA device emulation.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct LegacyEffect {
    pub(crate) tx_bytes: Vec<u8>,
    pub(crate) pulse_irq: Option<Gsi>,
    pub(crate) guest_reboot: bool,
}

#[derive(Clone, Default)]
struct PendingTrigger {
    fired: Rc<Cell<bool>>,
}

impl PendingTrigger {
    fn take(&self) -> bool {
        self.fired.replace(false)
    }
}

impl Trigger for PendingTrigger {
    type E = Infallible;

    fn trigger(&self) -> Result<(), Self::E> {
        self.fired.set(true);
        Ok(())
    }
}

/// Legacy ISA peripheral state owned exclusively by `vmm-main`.
pub(crate) struct LegacyDevices {
    serial: Serial<PendingTrigger, NoEvents, Vec<u8>>,
    serial_trigger: PendingTrigger,
    pending_rx: VecDeque<u8>,
    cmos_index: u8,
    cf9_latch: u8,
}

impl LegacyDevices {
    pub(crate) fn new() -> Self {
        let serial_trigger = PendingTrigger::default();
        let serial = Serial::new(serial_trigger.clone(), Vec::new());
        Self {
            serial,
            serial_trigger,
            pending_rx: VecDeque::new(),
            cmos_index: 0,
            cf9_latch: 0,
        }
    }

    /// Handles a guest PIO read into `data`.
    pub(crate) fn pio_read(&mut self, port: PioPort, data: &mut [u8]) -> LegacyEffect {
        let p = port.raw();
        let mut effect = LegacyEffect::default();

        if (SERIAL_COM1_BASE..=SERIAL_COM1_END).contains(&p) {
            if let Some(first) = data.first_mut() {
                *first = self.serial.read((p - SERIAL_COM1_BASE) as u8);
            }
            for byte in data.iter_mut().skip(1) {
                *byte = 0;
            }
            if !self.pending_rx.is_empty() {
                self.drain_pending_rx();
            }
            self.collect_serial_effect(&mut effect);
            return effect;
        }

        match p {
            I8042_DATA_PORT | I8042_CMD_PORT => {
                data.fill(0);
            }
            CMOS_INDEX_PORT => {
                data.fill(self.cmos_index);
            }
            CMOS_DATA_PORT => {
                // Report UIP=0 on Status A (0x0a) and VRT=1 on Status D (0x0d) so Linux's
                // mc146818 probe completes immediately instead of spinning on 0xff.
                let val = match self.cmos_index & 0x7f {
                    CMOS_REG_STATUS_A => 0x00,
                    CMOS_REG_STATUS_D => CMOS_STATUS_D_VRT,
                    _ => 0x00,
                };
                data.fill(val);
            }
            PCI_RESET_PORT => {
                data.fill(self.cf9_latch);
            }
            _ => {
                data.fill(0xff);
            }
        }

        effect
    }

    /// Handles a guest PIO write from `data`.
    pub(crate) fn pio_write(&mut self, port: PioPort, data: &[u8]) -> LegacyEffect {
        let p = port.raw();
        let mut effect = LegacyEffect::default();

        if (SERIAL_COM1_BASE..=SERIAL_COM1_END).contains(&p) {
            let offset = (p - SERIAL_COM1_BASE) as u8;
            for &byte in data {
                let _ = self.serial.write(offset, byte);
            }
            self.collect_serial_effect(&mut effect);
            return effect;
        }

        let first = data.first().copied().unwrap_or(0);
        match p {
            I8042_CMD_PORT if first == I8042_CMD_CPU_RESET => {
                effect.guest_reboot = true;
            }
            CMOS_INDEX_PORT => {
                self.cmos_index = first;
            }
            PCI_RESET_PORT => {
                self.cf9_latch = first;
                if (first & PCI_RESET_CPU_BIT) != 0 {
                    effect.guest_reboot = true;
                }
            }
            _ => {}
        }

        effect
    }

    /// Returns whether the staging buffer in front of the 16550A RX FIFO can accept more bytes.
    pub(crate) fn can_accept_serial_rx(&self) -> bool {
        self.pending_rx.len() < MAX_PENDING_SERIAL_RX
    }

    /// Stages host console input bytes into the serial RX buffer, draining as many as fit into
    /// the 16550A FIFO, and returns any resulting IRQ pulse effect.
    pub(crate) fn enqueue_serial_rx(&mut self, bytes: &[u8]) -> LegacyEffect {
        let mut effect = LegacyEffect::default();
        if !bytes.is_empty() {
            self.pending_rx.extend(bytes);
            self.drain_pending_rx();
            self.collect_serial_effect(&mut effect);
        }
        effect
    }

    fn drain_pending_rx(&mut self) {
        let cap = self.serial.fifo_capacity();
        if cap == 0 || self.pending_rx.is_empty() {
            return;
        }
        let take = cap.min(self.pending_rx.len());
        let mut chunk = Vec::with_capacity(take);
        for _ in 0..take {
            if let Some(byte) = self.pending_rx.pop_front() {
                chunk.push(byte);
            }
        }
        let _ = self.serial.enqueue_raw_bytes(&chunk);
    }

    fn collect_serial_effect(&mut self, effect: &mut LegacyEffect) {
        let writer = self.serial.writer_mut();
        if !writer.is_empty() {
            effect.tx_bytes.append(writer);
        }
        if self.serial_trigger.take() {
            effect.pulse_irq = Some(SERIAL_COM1_GSI);
        }
    }
}

#[cfg(test)]
mod tests {
    use primitive::PioPort;

    use super::{
        CMOS_DATA_PORT, CMOS_INDEX_PORT, I8042_CMD_CPU_RESET, I8042_CMD_PORT, LegacyDevices,
        PCI_RESET_PORT, SERIAL_COM1_BASE, SERIAL_COM1_GSI,
    };

    #[test]
    fn serial_tx_rx_and_reset_ports_emit_pure_effects() {
        let mut dev = LegacyDevices::new();

        let tx = dev.pio_write(PioPort::new(SERIAL_COM1_BASE), b"Hi");
        assert_eq!(tx.tx_bytes, b"Hi");
        assert!(!tx.guest_reboot);

        // Enable Received Data Available interrupt (IER = 0x01).
        let _ = dev.pio_write(PioPort::new(SERIAL_COM1_BASE + 1), &[0x01]);
        let rx = dev.enqueue_serial_rx(b"Z");
        assert_eq!(rx.pulse_irq, Some(SERIAL_COM1_GSI));
        let mut read_byte = [0u8; 1];
        let _ = dev.pio_read(PioPort::new(SERIAL_COM1_BASE), &mut read_byte);
        assert_eq!(read_byte, *b"Z");

        // CMOS status A returns UIP=0 (never 0xff).
        let _ = dev.pio_write(PioPort::new(CMOS_INDEX_PORT), &[0x0a]);
        let mut cmos = [0xffu8; 1];
        let _ = dev.pio_read(PioPort::new(CMOS_DATA_PORT), &mut cmos);
        assert_eq!(cmos[0], 0x00);

        // i8042 and 0xcf9 trigger GuestReboot.
        assert!(
            dev.pio_write(PioPort::new(I8042_CMD_PORT), &[I8042_CMD_CPU_RESET])
                .guest_reboot
        );
        assert!(
            dev.pio_write(PioPort::new(PCI_RESET_PORT), &[0x06])
                .guest_reboot
        );
    }

    #[test]
    fn serial_rx_staging_preserves_bytes_beyond_hardware_fifo() {
        let mut dev = LegacyDevices::new();
        let _ = dev.pio_write(PioPort::new(SERIAL_COM1_BASE + 1), &[0x01]);

        let payload: Vec<u8> = (0u8..200).collect();
        let _ = dev.enqueue_serial_rx(&payload);

        let mut received = Vec::with_capacity(payload.len());
        let mut byte = [0u8; 1];
        for _ in 0..payload.len() {
            let _ = dev.pio_read(PioPort::new(SERIAL_COM1_BASE), &mut byte);
            received.push(byte[0]);
        }
        assert_eq!(received, payload);
    }
}
