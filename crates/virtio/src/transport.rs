use std::fmt::{self, Display, Formatter};

use pci::{BarIndex, Function};
use primitive::Gpa;
use serde::{Deserialize, Serialize};

use crate::bar::{self, Register};
use crate::queue::{QueueConfig, QueueConfigError};

/// `VIRTIO_F_VERSION_1`, without which a driver expects the legacy interface.
const FEATURE_VERSION_1: u64 = 1 << 32;

/// `VIRTIO_F_EVENT_IDX`. It is for the device to offer, because it takes care of its queues.
pub(crate) const FEATURE_EVENT_IDX: u64 = 1 << 29;

/// Vector number that stands for no interrupt.
const NO_VECTOR: u16 = 0xffff;

// Device status bits (Virtio 1.4, 2.1).
const ACKNOWLEDGE: u8 = 1;
const DRIVER: u8 = 2;
const DRIVER_OK: u8 = 4;
const FEATURES_OK: u8 = 8;
const NEEDS_RESET: u8 = 64;
const FAILED: u8 = 128;

// Offsets in the common configuration structure (4.1.4.3).
const DEVICE_FEATURE_SELECT: usize = 0x00;
const DEVICE_FEATURE: usize = 0x04;
const DRIVER_FEATURE_SELECT: usize = 0x08;
const DRIVER_FEATURE: usize = 0x0c;
const CONFIG_VECTOR: usize = 0x10;
const NUM_QUEUES: usize = 0x12;
const DEVICE_STATUS: usize = 0x14;
const QUEUE_SELECT: usize = 0x16;
const QUEUE_SIZE: usize = 0x18;
const QUEUE_VECTOR: usize = 0x1a;
const QUEUE_ENABLE: usize = 0x1c;
const QUEUE_NOTIFY_OFF: usize = 0x1e;
const QUEUE_DESCRIPTORS: usize = 0x20;
const QUEUE_AVAILABLE: usize = 0x28;
const QUEUE_USED: usize = 0x30;
/// The driver writes the two halves of a 64-bit register separately.
const HALF: usize = 4;

/// Virtio device type (Virtio 1.4, 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceKind {
    Block = 2,
    Console = 3,
}

impl Display for DeviceKind {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Block => "disk",
            Self::Console => "console",
        })
    }
}

/// What a device tells the driver about itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceDescription {
    pub kind: DeviceKind,
    /// Features the device offers besides `VIRTIO_F_VERSION_1`, which always is.
    pub features: u64,
    /// The largest size of each queue.
    pub queue_sizes: Vec<u16>,
    /// Device-specific configuration, which the driver only reads.
    pub config: Vec<u8>,
}

/// Something the driver asked for that takes more than registers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Start serving the queues.
    Activate(Activation),
    /// Stop using guest memory, then call [`Transport::finish_reset`]. Until then the driver sees
    /// that the reset is in progress.
    Reset,
    /// There may be new buffers in this queue.
    Notify(u16),
    /// Raise this MSI-X vector, because the device status has changed.
    ConfigChanged { vector: u16 },
}

/// Everything about a device that the driver has decided when it starts using it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Activation {
    /// The features both sides support.
    pub features: u64,
    /// `None` for the queues the driver does not use.
    pub queues: Vec<Option<QueueSetup>>,
    /// MSI-X vector for configuration changes.
    pub config_vector: Option<u16>,
}

/// A queue the driver uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueSetup {
    pub config: QueueConfig,
    /// MSI-X vector to raise after using buffers.
    pub vector: Option<u16>,
}

/// Registers of one queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct QueueRegisters {
    size: u16,
    vector: u16,
    enabled: bool,
    descriptors: u64,
    available: u64,
    used: u64,
}

/// Registers that a reset returns to their initial values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Registers {
    device_feature_select: u32,
    driver_feature_select: u32,
    driver_features: u64,
    config_vector: u16,
    status: u8,
    queue_select: u16,
    queues: Vec<QueueRegisters>,
}

impl Registers {
    fn new(queue_sizes: &[u16]) -> Self {
        let queue = |&size: &u16| QueueRegisters {
            size,
            vector: NO_VECTOR,
            enabled: false,
            descriptors: 0,
            available: 0,
            used: 0,
        };
        Self {
            device_feature_select: 0,
            driver_feature_select: 0,
            driver_features: 0,
            config_vector: NO_VECTOR,
            status: 0,
            queue_select: 0,
            queues: queue_sizes.iter().map(queue).collect(),
        }
    }
}

/// Who may use the queues.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    /// Nobody; the driver sets the device up.
    Setup,
    /// The device, as the last [`Activation`] says. The registers do not change meanwhile.
    Active,
    /// The device, until it has let go of them.
    Resetting,
}

/// Why a [`Transport`] that was written down cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TransportMismatchError {
    #[error("the device has another size or other features")]
    Device,
    #[error("the registers contradict each other")]
    Registers,
}

/// The driver's side of a virtio device: its registers in the BAR.
///
/// It is its own state, to be written down and put back by [`Self::with_saved`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transport {
    device: DeviceDescription,
    registers: Registers,
    phase: Phase,
}

impl Transport {
    pub fn new(mut device: DeviceDescription) -> Self {
        device.features |= FEATURE_VERSION_1;
        Self {
            registers: Registers::new(&device.queue_sizes),
            device,
            phase: Phase::Setup,
        }
    }

    /// Returns `saved` if it is of the same device as this one, which the driver has not used yet.
    pub fn with_saved(self, saved: Self) -> Result<Self, TransportMismatchError> {
        if saved.device != self.device {
            return Err(TransportMismatchError::Device);
        }
        let in_use = saved.phase != Phase::Setup;
        // Until the device accepts the features, the driver may have written anything there.
        let accepted = in_use || saved.registers.status & FEATURES_OK != 0;
        let valid = saved.registers.queues.len() == self.registers.queues.len()
            && (!accepted || saved.accepts_driver_features())
            && (!in_use || saved.activation().is_ok());
        valid
            .then_some(saved)
            .ok_or(TransportMismatchError::Registers)
    }

    /// Creates the PCI function through which the driver finds and reaches the device. Accesses to
    /// its BAR that are not for MSI-X belong to [`Self::read`] and [`Self::write`].
    ///
    /// # Panics
    ///
    /// If the device has more queues or configuration than fits in the BAR.
    pub fn pci_function(&self) -> Function {
        bar::pci_function(&self.device)
    }

    /// Returns the BAR and the offset in it that the driver writes to notify the device of new
    /// buffers in `queue`. Such a write may also be handled without [`Self::write`].
    pub fn doorbell(queue: u16) -> (BarIndex, u64) {
        bar::doorbell(queue)
    }

    /// Reads from the BAR at `offset`. What does not exist reads as zero.
    pub fn read(&self, offset: u64, data: &mut [u8]) {
        let copy = |from: &[u8], offset: usize, data: &mut [u8]| {
            let bytes = from.iter().copied().skip(offset);
            for (byte, value) in data.iter_mut().zip(bytes.chain(std::iter::repeat(0))) {
                *byte = value;
            }
        };
        match bar::decode(offset) {
            Some(Register::Common(offset)) => copy(&self.common(), offset, data),
            Some(Register::Device(offset)) => copy(&self.device.config, offset, data),
            Some(Register::Doorbell(_)) | None => data.fill(0),
        }
    }

    /// Writes to the BAR at `offset`, and returns what the driver asks for by that.
    pub fn write(&mut self, offset: u64, data: &[u8]) -> Option<Effect> {
        match bar::decode(offset)? {
            Register::Common(offset) => self.write_common(offset, data),
            Register::Device(_) => None,
            Register::Doorbell(queue) => self.notify(queue),
        }
    }

    /// Completes a reset, after which the driver may set the device up again.
    pub fn finish_reset(&mut self) {
        self.registers = Registers::new(&self.device.queue_sizes);
        self.phase = Phase::Setup;
    }

    /// Whether the driver waits for [`Self::finish_reset`].
    pub fn is_resetting(&self) -> bool {
        self.phase == Phase::Resetting
    }

    /// Whether the driver has started the device, and has no reason to reset it.
    pub fn is_working(&self) -> bool {
        self.phase == Phase::Active && self.registers.status & NEEDS_RESET == 0
    }

    /// Tells the driver that the device has failed and works again only after a reset.
    pub fn fail(&mut self) -> Option<Effect> {
        self.registers.status |= NEEDS_RESET;
        // Drivers do not expect interrupts before `DRIVER_OK`.
        let vector = self.registers.config_vector;
        (self.registers.status & DRIVER_OK != 0 && vector != NO_VECTOR)
            .then_some(Effect::ConfigChanged { vector })
    }

    fn selected_queue(&mut self) -> Option<&mut QueueRegisters> {
        self.registers
            .queues
            .get_mut(usize::from(self.registers.queue_select))
    }

    /// Returns the common configuration structure as the driver reads it.
    fn common(&self) -> [u8; 0x40] {
        let registers = &self.registers;
        let mut bytes = [0; 0x40];
        let mut put = |offset: usize, value: &[u8]| {
            bytes[offset..offset + value.len()].copy_from_slice(value);
        };
        put(
            DEVICE_FEATURE_SELECT,
            &registers.device_feature_select.to_le_bytes(),
        );
        let features = feature_word(self.device.features, registers.device_feature_select);
        put(DEVICE_FEATURE, &features.to_le_bytes());
        put(
            DRIVER_FEATURE_SELECT,
            &registers.driver_feature_select.to_le_bytes(),
        );
        let features = feature_word(registers.driver_features, registers.driver_feature_select);
        put(DRIVER_FEATURE, &features.to_le_bytes());
        put(CONFIG_VECTOR, &registers.config_vector.to_le_bytes());
        put(NUM_QUEUES, &(registers.queues.len() as u16).to_le_bytes());
        put(DEVICE_STATUS, &[registers.status]);
        put(QUEUE_SELECT, &registers.queue_select.to_le_bytes());
        // A queue that does not exist has size 0.
        if let Some(queue) = registers.queues.get(usize::from(registers.queue_select)) {
            put(QUEUE_SIZE, &queue.size.to_le_bytes());
            put(QUEUE_VECTOR, &queue.vector.to_le_bytes());
            put(QUEUE_ENABLE, &u16::from(queue.enabled).to_le_bytes());
            put(QUEUE_NOTIFY_OFF, &registers.queue_select.to_le_bytes());
            put(QUEUE_DESCRIPTORS, &queue.descriptors.to_le_bytes());
            put(QUEUE_AVAILABLE, &queue.available.to_le_bytes());
            put(QUEUE_USED, &queue.used.to_le_bytes());
        }
        bytes
    }

    /// Writes a common configuration register. Drivers must access each with its own width
    /// (4.1.3.1), so anything else is ignored.
    fn write_common(&mut self, offset: usize, data: &[u8]) -> Option<Effect> {
        match *data {
            [value] if offset == DEVICE_STATUS => return self.write_status(value),
            [a, b] => self.write_u16(offset, u16::from_le_bytes([a, b])),
            [a, b, c, d] => self.write_u32(offset, u32::from_le_bytes([a, b, c, d])),
            _ => {}
        }
        None
    }

    fn write_u16(&mut self, offset: usize, value: u16) {
        // The one register that means nothing to the device.
        if offset == QUEUE_SELECT {
            self.registers.queue_select = value;
        }
        if self.phase != Phase::Setup {
            return;
        }
        // Reading back `NO_VECTOR` tells the driver that there is no such vector.
        let vectors = self.registers.queues.len() as u16 + 1;
        let vector = if value < vectors { value } else { NO_VECTOR };
        if offset == CONFIG_VECTOR {
            self.registers.config_vector = vector;
            return;
        }
        let Some(queue) = self.selected_queue() else {
            return;
        };
        match offset {
            QUEUE_VECTOR => queue.vector = vector,
            QUEUE_SIZE if !queue.enabled => queue.size = value,
            // A queue cannot be disabled except by a reset.
            QUEUE_ENABLE if value == 1 => queue.enabled = true,
            _ => {}
        }
    }

    fn write_u32(&mut self, offset: usize, value: u32) {
        match offset {
            DEVICE_FEATURE_SELECT => self.registers.device_feature_select = value,
            DRIVER_FEATURE_SELECT => self.registers.driver_feature_select = value,
            _ => {}
        }
        if self.phase != Phase::Setup {
            return;
        }
        if offset == DRIVER_FEATURE {
            if self.registers.status & FEATURES_OK == 0 {
                let select = self.registers.driver_feature_select;
                let features = &mut self.registers.driver_features;
                *features = with_feature_word(*features, select, value);
            }
            return;
        }
        let Some(queue) = self.selected_queue().filter(|queue| !queue.enabled) else {
            return;
        };
        for (register, address) in [
            (QUEUE_DESCRIPTORS, &mut queue.descriptors),
            (QUEUE_AVAILABLE, &mut queue.available),
            (QUEUE_USED, &mut queue.used),
        ] {
            if offset == register {
                *address = *address & !0xffff_ffff | u64::from(value);
            } else if offset == register + HALF {
                *address = *address & 0xffff_ffff | u64::from(value) << 32;
            }
        }
    }

    fn write_status(&mut self, value: u8) -> Option<Effect> {
        if value == 0 {
            return self.reset();
        }
        if self.phase == Phase::Resetting {
            return None;
        }
        // The driver only ever adds bits.
        let added = value & !self.registers.status;
        self.registers.status |= added & (ACKNOWLEDGE | DRIVER | FAILED);
        if added & FEATURES_OK != 0 && self.accepts_driver_features() {
            self.registers.status |= FEATURES_OK;
        }
        if added & DRIVER_OK != 0 && self.registers.status & FEATURES_OK != 0 {
            self.registers.status |= DRIVER_OK;
            return self.activate();
        }
        None
    }

    /// A driver that finds `FEATURES_OK` unset after setting it knows the device cannot work with
    /// the features it chose.
    fn accepts_driver_features(&self) -> bool {
        let chosen = self.registers.driver_features;
        chosen & !self.device.features == 0 && chosen & FEATURE_VERSION_1 != 0
    }

    /// Resets the device, as the driver does by writing 0 to its status. The driver can do
    /// nothing with it before [`Self::finish_reset`], which is part of this if it was not in use.
    pub fn reset(&mut self) -> Option<Effect> {
        match self.phase {
            Phase::Setup => {
                self.finish_reset();
                None
            }
            Phase::Active => {
                self.phase = Phase::Resetting;
                Some(Effect::Reset)
            }
            Phase::Resetting => None,
        }
    }

    /// Hands the queues to the device, unless one of them cannot be used.
    fn activate(&mut self) -> Option<Effect> {
        let Ok(activation) = self.activation() else {
            return self.fail();
        };
        self.phase = Phase::Active;
        Some(Effect::Activate(activation))
    }

    /// Returns what the driver has set up. As long as the device is active, this is what it was
    /// activated with.
    pub fn activation(&self) -> Result<Activation, QueueConfigError> {
        let vector = |vector| (vector != NO_VECTOR).then_some(vector);
        let queues = self.registers.queues.iter().zip(&self.device.queue_sizes);
        let queues: Result<_, QueueConfigError> = queues
            .map(|(queue, &max)| {
                let config = queue.enabled.then(|| {
                    QueueConfig::new(
                        queue.size,
                        max,
                        Gpa::new(queue.descriptors),
                        Gpa::new(queue.available),
                        Gpa::new(queue.used),
                    )
                });
                Ok(config.transpose()?.map(|config| QueueSetup {
                    config,
                    vector: vector(queue.vector),
                }))
            })
            .collect();
        Ok(Activation {
            features: self.registers.driver_features,
            queues: queues?,
            config_vector: vector(self.registers.config_vector),
        })
    }

    fn notify(&self, queue: u16) -> Option<Effect> {
        let enabled = self
            .registers
            .queues
            .get(usize::from(queue))
            .is_some_and(|queue| queue.enabled);
        (self.phase == Phase::Active && enabled).then_some(Effect::Notify(queue))
    }
}

/// Returns the 32 feature bits that `select` chooses.
const fn feature_word(features: u64, select: u32) -> u32 {
    match select {
        0 => features as u32,
        1 => (features >> 32) as u32,
        _ => 0,
    }
}

/// Returns `features` with the 32 bits that `select` chooses replaced.
const fn with_feature_word(features: u64, select: u32, word: u32) -> u64 {
    match select {
        0 => features & !0xffff_ffff | word as u64,
        1 => features & 0xffff_ffff | (word as u64) << 32,
        _ => features,
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    const DOORBELLS: u64 = 0x3000;
    const FEATURE: u64 = 1 << 9;

    fn transport() -> Transport {
        Transport::new(DeviceDescription {
            kind: DeviceKind::Block,
            features: FEATURE,
            queue_sizes: vec![256, 64],
            config: vec![1, 2, 3, 4, 5],
        })
    }

    fn write<const N: usize>(
        transport: &mut Transport,
        offset: usize,
        data: [u8; N],
    ) -> Option<Effect> {
        transport.write(offset as u64, &data)
    }

    fn read<const N: usize>(transport: &Transport, offset: usize) -> [u8; N] {
        let mut data = [0xaa; N];
        transport.read(offset as u64, &mut data);
        data
    }

    fn status(transport: &Transport) -> u8 {
        read::<1>(transport, DEVICE_STATUS)[0]
    }

    fn choose_features(transport: &mut Transport, features: u64) {
        for select in [0, 1] {
            write(transport, DRIVER_FEATURE_SELECT, u32::to_le_bytes(select));
            let word = feature_word(features, select);
            write(transport, DRIVER_FEATURE, word.to_le_bytes());
        }
    }

    /// Does what a driver does before `DRIVER_OK`, using only queue 1, at `descriptors`.
    fn set_up(transport: &mut Transport, descriptors: u64) {
        write(transport, DEVICE_STATUS, [ACKNOWLEDGE]);
        write(transport, DEVICE_STATUS, [ACKNOWLEDGE | DRIVER]);
        choose_features(transport, FEATURE_VERSION_1 | FEATURE);
        write(
            transport,
            DEVICE_STATUS,
            [ACKNOWLEDGE | DRIVER | FEATURES_OK],
        );
        assert_ne!(status(transport) & FEATURES_OK, 0);

        write(transport, QUEUE_SELECT, [1, 0]);
        write(transport, QUEUE_SIZE, 32_u16.to_le_bytes());
        write(transport, QUEUE_VECTOR, [2, 0]);
        for (register, address) in [
            (QUEUE_DESCRIPTORS, descriptors),
            (QUEUE_AVAILABLE, 0x2_0000_2000),
            (QUEUE_USED, 0x3000),
        ] {
            write(transport, register, (address as u32).to_le_bytes());
            let high = (address >> 32) as u32;
            write(transport, register + HALF, high.to_le_bytes());
        }
        write(transport, QUEUE_ENABLE, [1, 0]);
    }

    fn driver_ok(transport: &mut Transport) -> Option<Effect> {
        let value = ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK;
        write(transport, DEVICE_STATUS, [value])
    }

    #[test]
    fn activation_reports_what_the_driver_set_up() {
        let mut transport = transport();
        set_up(&mut transport, 0x1000);
        assert_eq!(transport.write(DOORBELLS + 4, &[1, 0]), None);

        let config = QueueConfig::new(32, 64, 0x1000.into(), 0x2_0000_2000.into(), 0x3000.into());
        let activation = Activation {
            features: FEATURE_VERSION_1 | FEATURE,
            queues: vec![
                None,
                Some(QueueSetup {
                    config: config.unwrap(),
                    vector: Some(2),
                }),
            ],
            config_vector: None,
        };
        assert_eq!(
            driver_ok(&mut transport),
            Some(Effect::Activate(activation))
        );
        // Only once.
        assert_eq!(driver_ok(&mut transport), None);

        assert_eq!(
            transport.write(DOORBELLS + 4, &[1, 0]),
            Some(Effect::Notify(1))
        );
        assert_eq!(transport.write(DOORBELLS, &[0, 0]), None);
        assert_eq!(transport.write(DOORBELLS + 8, &[2, 0]), None);
    }

    #[test]
    fn features_the_device_does_not_have_are_refused() {
        for features in [FEATURE, FEATURE_VERSION_1 | 1] {
            let mut transport = transport();
            choose_features(&mut transport, features);
            write(&mut transport, DEVICE_STATUS, [FEATURES_OK]);
            assert_eq!(status(&transport) & FEATURES_OK, 0);
            assert_eq!(driver_ok(&mut transport), None);
        }
    }

    #[test]
    fn a_queue_that_cannot_exist_fails_the_device_until_it_is_reset() {
        let mut transport = transport();
        set_up(&mut transport, 0x1001);
        write(&mut transport, CONFIG_VECTOR, [0, 0]);
        let interrupt = Effect::ConfigChanged { vector: 0 };
        assert_eq!(driver_ok(&mut transport), Some(interrupt));
        assert_ne!(status(&transport) & NEEDS_RESET, 0);

        assert_eq!(write(&mut transport, DEVICE_STATUS, [0]), None);
        assert_eq!(status(&transport), 0);
        set_up(&mut transport, 0x1000);
        let effect = driver_ok(&mut transport);
        assert!(matches!(effect, Some(Effect::Activate(_))));
    }

    #[test]
    fn a_reset_is_visible_only_when_the_device_has_finished_it() {
        let mut transport = transport();
        set_up(&mut transport, 0x1000);
        driver_ok(&mut transport);

        let reset = write(&mut transport, DEVICE_STATUS, [0]);
        assert_eq!(reset, Some(Effect::Reset));
        assert_ne!(status(&transport), 0);
        assert_eq!(write(&mut transport, DEVICE_STATUS, [0]), None);
        assert_eq!(driver_ok(&mut transport), None);
        assert_eq!(transport.write(DOORBELLS + 4, &[1, 0]), None);

        transport.finish_reset();
        assert_eq!(transport, super::tests::transport());
    }

    #[test]
    fn an_active_device_keeps_its_queues() {
        let mut transport = transport();
        set_up(&mut transport, 0x1000);
        driver_ok(&mut transport);
        let before = transport.clone();
        write(&mut transport, QUEUE_SIZE, [16, 0]);
        write(&mut transport, QUEUE_VECTOR, [0, 0]);
        write(&mut transport, QUEUE_DESCRIPTORS, [0; 4]);
        choose_features(&mut transport, 0);
        write(&mut transport, DRIVER_FEATURE_SELECT, [1, 0, 0, 0]);
        assert_eq!(transport, before);
    }

    #[test]
    fn only_the_same_device_can_take_over_registers() {
        let mut used = transport();
        set_up(&mut used, 0x1000);
        let Some(Effect::Activate(activation)) = driver_ok(&mut used) else {
            panic!("the device starts");
        };
        let restored = transport().with_saved(used.clone()).unwrap();
        assert_eq!(restored, used);
        assert_eq!(restored.activation(), Ok(activation));

        let with = |change: fn(&mut Transport)| {
            let mut saved = used.clone();
            change(&mut saved);
            transport().with_saved(saved)
        };
        let device = Err(TransportMismatchError::Device);
        assert_eq!(with(|saved| saved.device.config[0] = 9), device);
        assert_eq!(with(|saved| saved.device.features = 0), device);
        let registers = Err(TransportMismatchError::Registers);
        assert_eq!(with(|saved| saved.registers.queues.clear()), registers);
        assert_eq!(
            with(|saved| saved.registers.driver_features |= 1),
            registers
        );
        assert_eq!(with(|saved| saved.registers.queues[1].size = 3), registers);
    }

    #[test]
    fn registers_can_be_put_back_whatever_the_driver_wrote_to_them() {
        let refused = [FEATURE_VERSION_1 | 1, FEATURE, u64::MAX];
        for features in refused {
            let mut chosen = transport();
            choose_features(&mut chosen, features);
            assert_eq!(transport().with_saved(chosen.clone()), Ok(chosen.clone()));
            // The device refuses them, and the driver may choose again.
            write(&mut chosen, DEVICE_STATUS, [FEATURES_OK]);
            assert_eq!(status(&chosen) & FEATURES_OK, 0);
            assert_eq!(transport().with_saved(chosen.clone()), Ok(chosen));
        }

        // Nobody can have accepted them, however.
        let registers = Err(TransportMismatchError::Registers);
        for features in refused {
            let mut accepted = transport();
            choose_features(&mut accepted, features);
            accepted.registers.status |= FEATURES_OK;
            assert_eq!(transport().with_saved(accepted.clone()), registers);
            accepted.registers.status = 0;
            accepted.phase = Phase::Active;
            assert_eq!(transport().with_saved(accepted), registers);
        }
    }

    #[test]
    fn registers_read_back_what_exists() {
        let mut transport = transport();
        assert_eq!(read(&transport, NUM_QUEUES), [2, 0]);
        assert_eq!(read(&transport, QUEUE_SIZE), [0, 1]);
        write(&mut transport, QUEUE_SELECT, [2, 0]);
        assert_eq!(read(&transport, QUEUE_SIZE), [0, 0]);
        write(&mut transport, CONFIG_VECTOR, [3, 0]);
        assert_eq!(read(&transport, CONFIG_VECTOR), [0xff, 0xff]);
        write(&mut transport, CONFIG_VECTOR, [2, 0]);
        assert_eq!(read(&transport, CONFIG_VECTOR), [2, 0]);
        write(&mut transport, DEVICE_FEATURE_SELECT, [1, 0, 0, 0]);
        assert_eq!(read(&transport, DEVICE_FEATURE), [1, 0, 0, 0]);

        assert_eq!(read(&transport, 0x2002), [3, 4, 5, 0]);
        assert_eq!(read(&transport, 0x1000), [0]);
    }

    #[test]
    fn capabilities_lead_the_driver_to_each_structure() {
        let function = transport().pci_function();
        assert_eq!(function.msix_vectors(), 3);
        let byte = |offset: u8| {
            let mut data = [0];
            function.read_config(offset.into(), &mut data);
            data[0]
        };
        let word = |offset: u8| {
            let mut data = [0; 4];
            function.read_config(offset.into(), &mut data);
            u32::from_le_bytes(data)
        };
        assert_eq!(word(0x00), 0x1042_1af4);
        assert_eq!(byte(0x08), 1);

        let mut structures = Vec::new();
        let mut next = byte(0x34);
        while next != 0 {
            if byte(next) == 0x09 {
                assert_eq!(byte(next + 4), 0, "everything is in BAR 0");
                let len = byte(next + 2);
                structures.push((byte(next + 3), len, word(next + 8), word(next + 12)));
                if len == 20 {
                    assert_eq!(word(next + 16), 4);
                }
            }
            next = byte(next + 1);
        }
        structures.sort_unstable();
        let expected = [
            (1, 16, 0x0000, 0x40),
            (2, 20, 0x3000, 8),
            (3, 16, 0x1000, 1),
            (4, 16, 0x2000, 5),
        ];
        assert_eq!(structures, expected);
    }

    proptest! {
        /// The device is told to start only when it is idle, and to stop only when it runs.
        #[test]
        fn activations_and_resets_alternate_whatever_the_driver_writes(
            writes in prop::collection::vec(
                (
                    prop_oneof![0..0x40_u64, Just(DEVICE_STATUS as u64), any::<u64>()],
                    prop::collection::vec(any::<u8>(), 0..=8),
                    any::<bool>(),
                ),
                0..64,
            ),
        ) {
            let mut transport = transport();
            set_up(&mut transport, 0x1000);
            let mut active = driver_ok(&mut transport).is_some();
            prop_assert!(active);
            for (offset, data, finish) in writes {
                match transport.write(offset, &data) {
                    Some(Effect::Activate(_)) => {
                        prop_assert!(!active);
                        active = true;
                    }
                    Some(Effect::Reset) => {
                        prop_assert!(active);
                        prop_assert_ne!(status(&transport), 0);
                        if finish {
                            transport.finish_reset();
                            active = false;
                        }
                    }
                    Some(Effect::Notify(_)) => prop_assert!(active),
                    Some(Effect::ConfigChanged { .. }) => prop_assert!(!active),
                    None => {}
                }
                transport.read(offset, &mut vec![0; data.len()]);
            }
        }
    }
}

#[cfg(kani)]
mod proofs {
    use super::{feature_word, with_feature_word};

    #[kani::proof]
    fn feature_words_are_independent() {
        let (features, word): (u64, u32) = kani::any();
        let (written, other): (u32, u32) = kani::any();
        kani::assume(written < 2 && other < 2 && written != other);
        let after = with_feature_word(features, written, word);
        assert_eq!(feature_word(after, written), word);
        assert_eq!(feature_word(after, other), feature_word(features, other));
    }
}
