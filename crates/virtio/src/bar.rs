//! Where things are in the one BAR of a virtio device, and the capabilities that tell the driver
//! (Virtio 1.4, 4.1.4).
//!
//! Each structure has pages of its own. The doorbells in particular must not share one with
//! registers, so that KVM can take them over.

use std::num::NonZeroU16;

use pci::{Bar, BarIndex, BarWidth, ClassCode, DeviceId, Function, MsixLayout};
use primitive::Pow2;

use crate::transport::{DeviceDescription, DeviceKind};

const SIZE: Pow2 = Pow2::new(0x8000).expect("a power of two");
const COMMON: u32 = 0x0000;
const COMMON_SIZE: u32 = 0x40;
const ISR: u32 = 0x1000;
const ISR_SIZE: u32 = 1;
const DEVICE: u32 = 0x2000;
const DOORBELLS: u32 = 0x3000;
/// Distance of the doorbells of two queues.
const DOORBELL_SIZE: u32 = 4;
const MSIX_TABLE: u32 = 0x4000;
const MSIX_PENDING: u32 = 0x6000;

/// More queues than any device has. The doorbells and vectors of this many still fit.
const MAX_QUEUES: usize = 256;

// Structure types (`cfg_type`).
const TYPE_COMMON: u8 = 1;
const TYPE_NOTIFY: u8 = 2;
const TYPE_ISR: u8 = 3;
const TYPE_DEVICE: u8 = 4;

const VENDOR: u16 = 0x1af4;
/// The PCI device ID is this plus the virtio device type.
const DEVICE_ID_BASE: u16 = 0x1040;
/// Lower revisions are for devices that support the legacy interface.
const REVISION: u8 = 1;

/// What an offset in the BAR refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Register {
    Common(usize),
    Device(usize),
    Doorbell(u16),
}

/// Returns what is at `offset`, or `None` if there is nothing the driver could change or read
/// anything but zeros from.
///
/// That includes the ISR status: it exists for interrupts by pin, which there are none of.
pub(crate) fn decode(offset: u64) -> Option<Register> {
    let offset = u32::try_from(offset).ok()?;
    match offset {
        COMMON..ISR if offset < COMMON + COMMON_SIZE => {
            Some(Register::Common((offset - COMMON) as usize))
        }
        DEVICE..DOORBELLS => Some(Register::Device((offset - DEVICE) as usize)),
        DOORBELLS..MSIX_TABLE if offset.is_multiple_of(DOORBELL_SIZE) => {
            let queue = (offset - DOORBELLS) / DOORBELL_SIZE;
            Some(Register::Doorbell(queue as u16))
        }
        _ => None,
    }
}

fn bar_index() -> BarIndex {
    BarIndex::new(0).expect("BAR 0 exists")
}

/// Returns the BAR and the offset in it of the doorbell of `queue`.
pub(crate) fn doorbell(queue: u16) -> (BarIndex, u64) {
    let offset = DOORBELLS + u32::from(queue) * DOORBELL_SIZE;
    (bar_index(), offset.into())
}

/// Creates the PCI function of a device, with an MSI-X vector for each queue and one for
/// configuration changes.
pub(crate) fn pci_function(device: &DeviceDescription) -> Function {
    let queues = device.queue_sizes.len();
    assert!(queues <= MAX_QUEUES, "too many queues");
    let config_len = u32::try_from(device.config.len()).expect("device configuration is small");
    assert!(config_len <= DOORBELLS - DEVICE, "too much configuration");

    let index = bar_index();
    let bar = Bar::new(index, BarWidth::Bits32, SIZE).expect("the BAR is large enough");
    let vectors = NonZeroU16::MIN.saturating_add(queues as u16);
    let msix = MsixLayout::new(vectors, index, MSIX_TABLE, MSIX_PENDING)
        .expect("the MSI-X structures do not overlap");
    let doorbells = queues as u32 * DOORBELL_SIZE;

    let mut function = Function::new(device_id(device.kind), class(device.kind))
        .with_bar(bar)
        .with_msix(msix)
        .with_vendor_capability(structure(TYPE_COMMON, COMMON, COMMON_SIZE))
        .with_vendor_capability(structure(TYPE_ISR, ISR, ISR_SIZE))
        .with_vendor_capability(notify_structure(doorbells));
    if config_len > 0 {
        function = function.with_vendor_capability(structure(TYPE_DEVICE, DEVICE, config_len));
    }
    function
}

fn device_id(kind: DeviceKind) -> DeviceId {
    DeviceId {
        vendor: VENDOR,
        device: DEVICE_ID_BASE + kind as u16,
        revision: REVISION,
    }
}

fn class(kind: DeviceKind) -> ClassCode {
    // The "other" subclass of the base class that fits.
    let base = match kind {
        DeviceKind::Block => 0x01,
        DeviceKind::Console => 0x07,
    };
    ClassCode {
        base,
        sub: 0x80,
        interface: 0,
    }
}

/// Returns `struct virtio_pci_cap` without the two bytes every capability starts with.
fn structure(cfg_type: u8, offset: u32, len: u32) -> [u8; 14] {
    let mut body = [0; 14];
    body[0] = 16;
    body[1] = cfg_type;
    // Then come the BAR, which is 0, an ID that only shared memory needs, and two bytes of padding.
    body[6..10].copy_from_slice(&offset.to_le_bytes());
    body[10..14].copy_from_slice(&len.to_le_bytes());
    body
}

/// Returns `struct virtio_pci_notify_cap` without the two bytes every capability starts with.
fn notify_structure(len: u32) -> [u8; 18] {
    let mut body = [0; 18];
    body[..14].copy_from_slice(&structure(TYPE_NOTIFY, DOORBELLS, len));
    body[0] = 20;
    body[14..].copy_from_slice(&DOORBELL_SIZE.to_le_bytes());
    body
}
