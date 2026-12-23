use memory::ViewGuard;
use primitive::Gpa;
use serde::{Deserialize, Serialize};
use virtio_queue::{Error, Queue, QueueOwnedT, QueueT};
use vmm_sys_util::eventfd::EventFd;

use crate::chain::{Buffers, Chain};
use crate::device::{DeviceError, Progress};
use crate::transport::{Activation, FEATURE_EVENT_IDX};

/// Where the driver placed a split virtqueue (Virtio 1.4, 2.7), checked as far as that is possible
/// without looking at guest memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueConfig {
    size: u16,
    descriptors: Gpa,
    available: Gpa,
    used: Gpa,
}

/// Why a virtqueue cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum QueueConfigError {
    #[error("queue size {size} is not a power of two up to {max}")]
    Size { size: u16, max: u16 },
    #[error("a queue area at {0:?} is misaligned or leaves the address space")]
    Area(Gpa),
}

impl QueueConfig {
    /// Checks the queue against the largest size the device supports.
    pub fn new(
        size: u16,
        max: u16,
        descriptors: Gpa,
        available: Gpa,
        used: Gpa,
    ) -> Result<Self, QueueConfigError> {
        if !size.is_power_of_two() || size > max {
            return Err(QueueConfigError::Size { size, max });
        }
        let entries = u64::from(size);
        // Alignment and size of each area. The rings end with the event index field.
        let areas = [
            (descriptors, 16, 16 * entries),
            (available, 2, 6 + 2 * entries),
            (used, 4, 6 + 8 * entries),
        ];
        for (start, align, len) in areas {
            if !area_fits(start.raw(), align, len) {
                return Err(QueueConfigError::Area(start));
            }
        }
        Ok(Self {
            size,
            descriptors,
            available,
            used,
        })
    }

    pub const fn size(&self) -> u16 {
        self.size
    }

    /// Creates the queue for a device that has not used any buffer yet.
    ///
    /// `event_idx` tells whether `VIRTIO_F_EVENT_IDX` was negotiated.
    pub fn to_queue(&self, event_idx: bool) -> Result<Queue, Error> {
        let halves = |addr: Gpa| (Some(addr.raw() as u32), Some((addr.raw() >> 32) as u32));
        let mut queue = Queue::new(self.size)?;
        let (low, high) = halves(self.descriptors);
        queue.set_desc_table_address(low, high);
        let (low, high) = halves(self.available);
        queue.set_avail_ring_address(low, high);
        let (low, high) = halves(self.used);
        queue.set_used_ring_address(low, high);
        queue.set_event_idx(event_idx);
        queue.set_ready(true);
        Ok(queue)
    }
}

/// How far the device is with a queue.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct QueuePosition {
    /// Index in the available ring of the next chain to take.
    next_available: u16,
    /// Index in the used ring for the next chain to give back.
    next_used: u16,
}

/// A queue in use, from the side of the device.
///
/// After an error it must not be used again until the driver has reset the device.
#[derive(Debug)]
pub(crate) struct DeviceQueue {
    queue: Queue,
    /// What to signal after using buffers. `None` if the driver polls.
    interrupt: Option<EventFd>,
}

impl DeviceQueue {
    /// Takes over the queue at `index` as the driver set it up.
    pub(crate) fn new(
        activation: &Activation,
        index: u16,
        interrupt: Option<EventFd>,
    ) -> Result<Self, DeviceError> {
        let setup = activation.queues.get(usize::from(index)).copied().flatten();
        let setup = setup.ok_or(DeviceError::NoQueue(index))?;
        let event_idx = activation.features & FEATURE_EVENT_IDX != 0;
        Ok(Self {
            queue: setup.config.to_queue(event_idx)?,
            interrupt,
        })
    }

    pub(crate) fn position(&self) -> QueuePosition {
        QueuePosition {
            next_available: self.queue.next_avail(),
            next_used: self.queue.next_used(),
        }
    }

    /// Has the device go on from `position`, instead of from the start of the rings.
    pub(crate) fn set_position(&mut self, position: QueuePosition) {
        self.queue.set_next_avail(position.next_available);
        self.queue.set_next_used(position.next_used);
    }

    /// Takes the next chain of buffers. If there is none, [`Progress::Idle`] means that the driver
    /// sends a notification with the next one.
    pub(crate) fn take(
        &mut self,
        view: &ViewGuard<'_>,
    ) -> Result<Result<Chain, Progress>, DeviceError> {
        let memory = view.short_view();
        if !self.queue.is_valid(&memory) {
            return Err(DeviceError::QueueOutsideMemory);
        }
        let Some(chain) = self.queue.iter(&memory)?.next() else {
            let more = self.queue.enable_notification(&memory)?;
            return Ok(Err(if more {
                Progress::Served
            } else {
                Progress::Idle
            }));
        };
        let head = chain.head_index();
        let buffers = Buffers::collect(chain).ok_or(DeviceError::Chain { head })?;
        Ok(Ok(Chain { head, buffers }))
    }

    /// Gives the chain at `head` back to the driver, with `written` bytes in its writable buffers.
    pub(crate) fn complete(
        &mut self,
        view: &ViewGuard<'_>,
        head: u16,
        written: u32,
    ) -> Result<(), DeviceError> {
        let memory = view.short_view();
        self.queue.add_used(&memory, head, written)?;
        if self.queue.needs_notification(&memory)?
            && let Some(interrupt) = &self.interrupt
        {
            // Fails only if 2^64 interrupts are pending, and then this one makes no difference.
            let _ = interrupt.write(1);
        }
        Ok(())
    }
}

/// Whether `len` bytes at `start` are aligned and end within the 64-bit address space.
const fn area_fits(start: u64, align: u64, len: u64) -> bool {
    start.is_multiple_of(align) && start.checked_add(len).is_some()
}

#[cfg(test)]
mod tests {
    use memory::host_page_size;
    use virtio_queue::QueueT;

    use super::{QueueConfig, QueueConfigError};
    use crate::testing::GuestRam;

    const DESCRIPTORS: u64 = 0x1000;
    const AVAILABLE: u64 = 0x2000;
    const USED: u64 = 0x3000;

    fn config(size: u16, areas: [u64; 3]) -> Result<QueueConfig, QueueConfigError> {
        let [descriptors, available, used] = areas.map(Into::into);
        QueueConfig::new(size, 256, descriptors, available, used)
    }

    #[test]
    fn rejects_queues_that_cannot_exist() {
        let good = [DESCRIPTORS, AVAILABLE, USED];
        assert!(config(256, good).is_ok());
        assert!(config(1, good).is_ok());
        for size in [0, 3, 512] {
            let error = QueueConfigError::Size { size, max: 256 };
            assert_eq!(config(size, good), Err(error));
        }
        for bad in [
            [DESCRIPTORS + 8, AVAILABLE, USED],
            [DESCRIPTORS, AVAILABLE + 1, USED],
            [DESCRIPTORS, AVAILABLE, USED + 2],
            [!0xf, AVAILABLE, USED],
        ] {
            assert!(matches!(config(16, bad), Err(QueueConfigError::Area(_))));
        }
    }

    #[test]
    fn serves_a_buffer_from_guest_memory_and_tracks_what_it_dirties() {
        let ram = GuestRam::new();
        let dirty = &ram.dirty;
        let mut reader = ram.domain.register().unwrap().online();
        let view = reader.view(&ram.cell);

        // One descriptor for the device to write to, made available at index 0.
        let mut descriptor = [0; 16];
        descriptor[0..8].copy_from_slice(&0x5000_u64.to_le_bytes());
        descriptor[8..12].copy_from_slice(&0x200_u32.to_le_bytes());
        descriptor[12] = 2;
        view.write(DESCRIPTORS.into(), &descriptor).unwrap();
        view.write((AVAILABLE + 2).into(), &1_u16.to_le_bytes())
            .unwrap();
        dirty.enable();

        let queue = config(16, [DESCRIPTORS, AVAILABLE, USED]).unwrap();
        let mut queue = queue.to_queue(false).unwrap();
        let memory = view.short_view();
        assert!(queue.is_valid(&memory));
        let chain = queue.pop_descriptor_chain(&memory).unwrap();
        let head = chain.head_index();
        let buffers: Vec<_> = chain.map(|descriptor| descriptor.len()).collect();
        assert_eq!(buffers, [0x200]);
        assert_eq!(dirty.take(), [0]);
        queue.add_used(&memory, head, 0x200).unwrap();
        assert!(queue.pop_descriptor_chain(&memory).is_none());

        let mut used = [0; 12];
        view.read(USED.into(), &mut used).unwrap();
        assert_eq!(used, [0, 0, 1, 0, 0, 0, 0, 0, 0, 2, 0, 0]);
        assert_eq!(dirty.take(), [1 << (USED / host_page_size().get())]);
    }
}

#[cfg(kani)]
mod proofs {
    use super::area_fits;

    #[kani::proof]
    fn an_area_that_fits_does_not_wrap() {
        let (start, len, shift): (u64, u64, u32) = kani::any();
        kani::assume(shift < 5);
        let align = 1 << shift;
        if area_fits(start, align, len) {
            assert!(start & (align - 1) == 0);
            assert!(start + len >= start);
        }
    }
}
