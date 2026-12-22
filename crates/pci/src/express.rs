//! The PCI Express capability, which every function has that is not a host bridge
//! (PCI Express Base Specification 7.5.3).

pub(crate) const CAPABILITY_ID: u8 = 0x10;

/// Length after the two bytes of the header.
const BODY_LEN: usize = 0x3a;

// Offsets from the start of the capability.
const CAPABILITIES: usize = 0x02;
const DEVICE_CAPABILITIES: usize = 0x04;
const DEVICE_CONTROL: usize = 0x08;
const LINK_CAPABILITIES: usize = 0x0c;
const LINK_CONTROL: usize = 0x10;
const LINK_STATUS: usize = 0x12;
const ROOT_CONTROL: usize = 0x1c;

const VERSION: u16 = 2;
const ROLE_BASED_ERROR_REPORTING: u32 = 1 << 15;
/// Relaxed ordering, no snoop, and read requests of up to 512 bytes, which are the defaults.
const DEVICE_CONTROL_DEFAULT: u16 = 0x2810;
/// Everything but extended tags, phantom functions, auxiliary power and function-level reset, which
/// the device capabilities say there are none of.
const DEVICE_CONTROL_WRITABLE: u16 = 0x78ff;
/// 2.5 GT/s and one lane, in the same place in the capabilities and the status.
const LINK_SPEED_AND_WIDTH: u16 = 0x11;
const LINK_ACTIVE_REPORTING: u32 = 1 << 20;
const LINK_ACTIVE: u16 = 1 << 13;
/// Common clock and extended synch, which change nothing here.
const LINK_CONTROL_WRITABLE: u16 = 0xc0;
/// Which errors are fatal to the system, and PME interrupts. No port has either to report.
const ROOT_CONTROL_WRITABLE: u16 = 0x0f;

/// What a function is within the PCI Express topology.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    /// A device behind a port.
    Endpoint,
    /// A port on the root bus. `number` tells the ports apart.
    RootPort { number: u8 },
    /// A device on the root bus, which has no link.
    IntegratedEndpoint,
}

impl Role {
    const fn code(self) -> u16 {
        match self {
            Self::Endpoint => 0,
            Self::RootPort { .. } => 4,
            Self::IntegratedEndpoint => 9,
        }
    }
}

/// Returns the capability after its header, and the bits of it the guest may change.
pub(crate) fn capability(role: Role) -> ([u8; BODY_LEN], [u8; BODY_LEN]) {
    let mut body = [0; BODY_LEN];
    let mut writable = [0; BODY_LEN];
    let put = |bytes: &mut [u8; BODY_LEN], offset: usize, value: &[u8]| {
        bytes[offset - 2..offset - 2 + value.len()].copy_from_slice(value);
    };

    let capabilities = VERSION | role.code() << 4;
    put(&mut body, CAPABILITIES, &capabilities.to_le_bytes());
    let device = ROLE_BASED_ERROR_REPORTING.to_le_bytes();
    put(&mut body, DEVICE_CAPABILITIES, &device);
    let control = DEVICE_CONTROL_DEFAULT.to_le_bytes();
    put(&mut body, DEVICE_CONTROL, &control);
    let control = DEVICE_CONTROL_WRITABLE.to_le_bytes();
    put(&mut writable, DEVICE_CONTROL, &control);

    let (link, status) = match role {
        Role::IntegratedEndpoint => return (body, writable),
        Role::Endpoint => (0, 0),
        Role::RootPort { number } => {
            let control = ROOT_CONTROL_WRITABLE.to_le_bytes();
            put(&mut writable, ROOT_CONTROL, &control);
            // There is a device behind every port, so the link is always up.
            let link = LINK_ACTIVE_REPORTING | u32::from(number) << 24;
            (link, LINK_ACTIVE)
        }
    };
    let link = link | u32::from(LINK_SPEED_AND_WIDTH);
    put(&mut body, LINK_CAPABILITIES, &link.to_le_bytes());
    let control = LINK_CONTROL_WRITABLE.to_le_bytes();
    put(&mut writable, LINK_CONTROL, &control);
    let status = status | LINK_SPEED_AND_WIDTH;
    put(&mut body, LINK_STATUS, &status.to_le_bytes());
    (body, writable)
}
