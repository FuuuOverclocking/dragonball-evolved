//! Concrete enum-based slow-path PIO/MMIO dispatch executed synchronously on `vmm-main`.

use primitive::PioPort;

use crate::devices::i8042::{self, I8042_COMMAND_PORT, I8042_DATA_PORT};
use crate::devices::power::{self, SLEEP_CONTROL_PORT, SLEEP_STATUS_PORT};
use crate::devices::{Devices, serial};
use crate::kvm::KvmVm;
use crate::lifecycle::{GuestExitEvent, StopCause};
use crate::machine::slow_exit_stats::SlowExitClass;
use crate::vcpu::SlowAccess;

/// Target device decoded from a guest PIO port address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PioRoute {
    Com1(u8),
    I8042,
    Sleep,
    Unclaimed,
}

/// Pure decoder mapping an x86 PIO port to a concrete slow-path device route.
pub(crate) const fn route_pio(port: PioPort) -> PioRoute {
    if let Some(offset) = serial::com1_offset(port) {
        PioRoute::Com1(offset)
    } else if port.raw() == I8042_DATA_PORT.raw() || port.raw() == I8042_COMMAND_PORT.raw() {
        PioRoute::I8042
    } else if port.raw() == SLEEP_CONTROL_PORT.raw() || port.raw() == SLEEP_STATUS_PORT.raw() {
        PioRoute::Sleep
    } else {
        PioRoute::Unclaimed
    }
}

impl PioRoute {
    const fn class(self) -> SlowExitClass {
        match self {
            Self::Com1(_) => SlowExitClass::Com1,
            Self::I8042 => SlowExitClass::I8042,
            Self::Sleep => SlowExitClass::Sleep,
            Self::Unclaimed => SlowExitClass::UnclaimedPio,
        }
    }
}

/// Result of handling one slow-path guest access on `vmm-main`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SlowOutcome {
    pub class: SlowExitClass,
    /// Bytes returned to the vCPU (`len` bytes for reads; empty for writes).
    pub reply: Vec<u8>,
    /// Optional lifecycle stop cause raised by this device access (e.g. i8042 CPU reset).
    pub stop: Option<StopCause>,
}

/// Dispatches a single slow-path PIO or MMIO exit to concrete `vmm-main` devices.
pub(crate) fn handle_slow_access(
    devices: &mut Devices,
    vm: &KvmVm,
    access: &SlowAccess,
) -> SlowOutcome {
    match access {
        SlowAccess::PioWrite { port, data } => {
            let mut stop = None;
            let route = route_pio(*port);
            match route {
                PioRoute::Com1(offset) => {
                    if let Some(serial) = &mut devices.serial {
                        for &byte in data {
                            // An irqfd write fails only on eventfd counter overflow; this is a
                            // local device fault and the guest keeps running.
                            let _ = serial.pio_write(offset, byte);
                        }
                    }
                }
                PioRoute::I8042 => {
                    if data.iter().any(|&b| i8042::write(*port, b).is_some()) {
                        stop = Some(StopCause::Guest(GuestExitEvent::Reset));
                    }
                }
                PioRoute::Sleep => {
                    if data.iter().any(|&b| power::write(*port, b).is_some()) {
                        stop = Some(StopCause::Guest(GuestExitEvent::Poweroff));
                    }
                }
                PioRoute::Unclaimed => {}
            }
            SlowOutcome {
                class: route.class(),
                reply: Vec::new(),
                stop,
            }
        }
        SlowAccess::PioRead { port, len } => {
            let route = route_pio(*port);
            let reply = match route {
                PioRoute::Com1(offset) => match &mut devices.serial {
                    Some(serial) => (0..*len).map(|_| serial.pio_read(offset)).collect(),
                    None => vec![0xff; *len],
                },
                PioRoute::I8042 => vec![i8042::read(*port); *len],
                PioRoute::Sleep => vec![power::read(*port); *len],
                PioRoute::Unclaimed => vec![0xff; *len],
            };
            SlowOutcome {
                class: route.class(),
                reply,
                stop: None,
            }
        }
        SlowAccess::MmioRead { addr, len } => {
            let mut reply = vec![0xff; *len];
            let class = if let Some((bdf, offset)) = devices.pci.decode_config(*addr) {
                devices.pci.read_config(bdf, offset, &mut reply);
                SlowExitClass::Ecam
            } else if devices.read_bar(*addr, &mut reply) {
                SlowExitClass::PciBar
            } else {
                SlowExitClass::UnclaimedMmio
            };
            SlowOutcome {
                class,
                reply,
                stop: None,
            }
        }
        SlowAccess::MmioWrite { addr, data } => {
            let class = if let Some((bdf, offset)) = devices.pci.decode_config(*addr) {
                devices.write_config(vm, bdf, offset, data);
                SlowExitClass::Ecam
            } else if devices.write_bar(vm, *addr, data) {
                SlowExitClass::PciBar
            } else {
                SlowExitClass::UnclaimedMmio
            };
            SlowOutcome {
                class,
                reply: Vec::new(),
                stop: None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use pci::Ecam;
    use primitive::{GpaRange, PioPort};
    use vmm_sys_util::eventfd::{EFD_NONBLOCK, EventFd};

    use super::{PioRoute, SlowOutcome, handle_slow_access, route_pio};
    use crate::devices::Devices;
    use crate::devices::pci::PciHost;
    use crate::devices::serial::SerialPort;
    use crate::devices::serial::testing::CaptureConsole;
    use crate::kvm::{KvmContext, KvmVm};
    use crate::lifecycle::{GuestExitEvent, StopCause};
    use crate::machine::slow_exit_stats::SlowExitClass;
    use crate::vcpu::SlowAccess;

    fn test_devices() -> (Devices, KvmVm, CaptureConsole) {
        let irq = EventFd::new(EFD_NONBLOCK).unwrap();
        let console = CaptureConsole::default();
        let devices = Devices {
            serial: Some(SerialPort::new(irq, Box::new(console.clone()))),
            pci: PciHost::new(
                Ecam::new(0xe000_0000.into(), 0).unwrap(),
                GpaRange::new(0xc000_0000.into(), 0xdfff_ffff.into()).unwrap(),
            ),
            virtio: BTreeMap::new(),
        };
        let ctx = KvmContext::from_dev_path("/dev/kvm").unwrap();
        let vm = KvmVm::create(&ctx).unwrap().create_irqchip().unwrap();
        (devices, vm, console)
    }

    #[test]
    fn route_pio_handles_boundaries() {
        assert_eq!(route_pio(PioPort::new(0x5f)), PioRoute::Unclaimed);
        assert_eq!(route_pio(PioPort::new(0x60)), PioRoute::I8042);
        assert_eq!(route_pio(PioPort::new(0x61)), PioRoute::Unclaimed);
        assert_eq!(route_pio(PioPort::new(0x64)), PioRoute::I8042);
        assert_eq!(route_pio(PioPort::new(0x3f7)), PioRoute::Unclaimed);
        assert_eq!(route_pio(PioPort::new(0x3f8)), PioRoute::Com1(0));
        assert_eq!(route_pio(PioPort::new(0x3ff)), PioRoute::Com1(7));
        assert_eq!(route_pio(PioPort::new(0x400)), PioRoute::Unclaimed);
        assert_eq!(route_pio(PioPort::new(0x5ff)), PioRoute::Unclaimed);
        assert_eq!(route_pio(PioPort::new(0x600)), PioRoute::Sleep);
        assert_eq!(route_pio(PioPort::new(0x601)), PioRoute::Sleep);
        assert_eq!(route_pio(PioPort::new(0x602)), PioRoute::Unclaimed);
    }

    #[test]
    fn entering_s5_powers_the_guest_off() {
        let (mut devices, vm, _console) = test_devices();
        let mut write = |value| {
            let access = SlowAccess::PioWrite {
                port: PioPort::new(0x600),
                data: vec![value],
            };
            handle_slow_access(&mut devices, &vm, &access)
        };
        assert_eq!(write(5 << 2).stop, None);
        let off = write(5 << 2 | 1 << 5);
        let cause = StopCause::Guest(GuestExitEvent::Poweroff);
        assert_eq!((off.class, off.stop), (SlowExitClass::Sleep, Some(cause)));
    }

    #[test]
    fn com1_write_is_captured_and_lsr_read_succeeds() {
        let (mut devices, vm, console) = test_devices();
        let out = handle_slow_access(
            &mut devices,
            &vm,
            &SlowAccess::PioWrite {
                port: PioPort::new(0x3f8),
                data: b"ok".to_vec(),
            },
        );
        assert_eq!(
            out,
            SlowOutcome {
                class: SlowExitClass::Com1,
                reply: Vec::new(),
                stop: None,
            }
        );
        assert_eq!(console.contents(), b"ok");

        let lsr = handle_slow_access(
            &mut devices,
            &vm,
            &SlowAccess::PioRead {
                port: PioPort::new(0x3fd),
                len: 1,
            },
        );
        assert_eq!(lsr.stop, None);
        assert_eq!(lsr.reply.len(), 1);
        assert_ne!(lsr.reply[0] & (1 << 5), 0);
    }

    #[test]
    fn without_a_serial_port_its_registers_read_as_ones() {
        let (mut devices, vm, _console) = test_devices();
        devices.serial = None;
        let port = PioPort::new(0x3fd);
        let read = SlowAccess::PioRead { port, len: 1 };
        assert_eq!(
            handle_slow_access(&mut devices, &vm, &read).reply,
            vec![0xff]
        );
        let write = SlowAccess::PioWrite {
            port,
            data: vec![1],
        };
        assert_eq!(handle_slow_access(&mut devices, &vm, &write).stop, None);
    }

    #[test]
    fn i8042_reset_yields_guest_reset_and_unclaimed_reads_ff() {
        let (mut devices, vm, _console) = test_devices();
        let reset = handle_slow_access(
            &mut devices,
            &vm,
            &SlowAccess::PioWrite {
                port: PioPort::new(0x64),
                data: vec![0xfe],
            },
        );
        assert_eq!(
            reset,
            SlowOutcome {
                class: SlowExitClass::I8042,
                reply: Vec::new(),
                stop: Some(StopCause::Guest(GuestExitEvent::Reset)),
            }
        );

        let status = handle_slow_access(
            &mut devices,
            &vm,
            &SlowAccess::PioRead {
                port: PioPort::new(0x64),
                len: 1,
            },
        );
        assert_eq!(status.reply, vec![0]);

        let unclaimed_pio = handle_slow_access(
            &mut devices,
            &vm,
            &SlowAccess::PioRead {
                port: PioPort::new(0x80),
                len: 2,
            },
        );
        assert_eq!(unclaimed_pio.reply, vec![0xff, 0xff]);
        assert_eq!(unclaimed_pio.stop, None);
        assert_eq!(unclaimed_pio.class, SlowExitClass::UnclaimedPio);

        let unclaimed_mmio = handle_slow_access(
            &mut devices,
            &vm,
            &SlowAccess::MmioRead {
                addr: 0xd000_0000.into(),
                len: 4,
            },
        );
        assert_eq!(unclaimed_mmio.reply, vec![0xff; 4]);
        assert_eq!(unclaimed_mmio.stop, None);
        assert_eq!(unclaimed_mmio.class, SlowExitClass::UnclaimedMmio);
    }

    #[test]
    fn ecam_accesses_reach_configuration_space() {
        let (mut devices, vm, _console) = test_devices();
        let id = handle_slow_access(
            &mut devices,
            &vm,
            &SlowAccess::MmioRead {
                addr: 0xe000_0000.into(),
                len: 4,
            },
        );
        assert_eq!(id.class, SlowExitClass::Ecam);
        assert_ne!(id.reply, vec![0xff; 4]);

        let past_bus_0 = handle_slow_access(
            &mut devices,
            &vm,
            &SlowAccess::MmioRead {
                addr: 0xe010_0000.into(),
                len: 4,
            },
        );
        assert_eq!(past_bus_0.class, SlowExitClass::UnclaimedMmio);
        assert_eq!(past_bus_0.reply, vec![0xff; 4]);
    }
}
