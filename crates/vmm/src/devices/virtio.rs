//! `vmm-main`'s side of a virtio device: its registers, and its core while no worker has it.

use std::fs::File;
use std::io;
use std::sync::Arc;

use logger::{error, warn};
use memory::ViewCell;
use primitive::FunctionPath;
use serde::{Deserialize, Serialize};
use virtio::{
    Activation, Backend, BackendState, Core, CoreState, DeviceError, DeviceKind,
    DeviceMismatchError, Effect, Transport, TransportMismatchError,
};
use vmm_sys_util::eventfd::EventFd;

use crate::devices::custody::{self, Demand, Holder, Move};
use crate::vcpu::{ParkEpoch, RunTarget};
use crate::worker::{WorkerHandle, WorkerReport};

/// What the driver and the device know of each other.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct VirtioDeviceState {
    transport: Transport,
    backend: BackendState,
    /// `None` unless the device is working.
    core: Option<CoreState>,
}

/// The worker of a device is gone, and took with it what the device had.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the device at {0} is lost")]
pub(crate) struct DeviceLostError(FunctionPath);

/// Why a device does not start.
#[derive(Debug, thiserror::Error)]
pub(crate) enum StartError {
    #[error("duplicate an eventfd: {0}")]
    EventFd(#[from] io::Error),
    #[error(transparent)]
    Device(#[from] DeviceError),
}

/// Why a device cannot go on from the state of another.
#[derive(Debug, thiserror::Error)]
pub(crate) enum RestoreVirtioError {
    #[error(transparent)]
    Transport(#[from] TransportMismatchError),
    #[error(transparent)]
    Device(#[from] DeviceMismatchError),
    #[error(transparent)]
    Start(#[from] StartError),
    #[error("it is not clear whether the device was working")]
    Inconsistent,
}

pub(crate) struct VirtioDevice {
    /// What the device is and where, for messages.
    kind: DeviceKind,
    path: FunctionPath,
    transport: Transport,
    holder: Holder<Backend, Box<Core>>,
    /// What the device was told last, like the vCPUs.
    target: RunTarget,
    /// What to signal for each MSI-X vector.
    interrupts: Vec<EventFd>,
    memory: Arc<ViewCell>,
    worker: WorkerHandle,
}

impl VirtioDevice {
    pub(crate) fn new(
        path: FunctionPath,
        transport: Transport,
        backend: Backend,
        interrupts: Vec<EventFd>,
        memory: Arc<ViewCell>,
        worker: WorkerHandle,
    ) -> Self {
        Self {
            kind: backend.kind(),
            path,
            transport,
            holder: Holder::Backend(backend),
            target: RunTarget::default(),
            interrupts,
            memory,
            worker,
        }
    }

    pub(crate) fn read(&self, offset: u64, data: &mut [u8]) {
        self.transport.read(offset, data);
    }

    pub(crate) fn write(&mut self, offset: u64, data: &[u8]) {
        if let Some(effect) = self.transport.write(offset, data) {
            self.apply(effect);
        }
        self.settle();
    }

    /// Returns the file with the contents of a disk, unless a worker has it.
    pub(crate) fn disk(&self) -> Option<&File> {
        match &self.holder {
            Holder::Backend(backend) => backend.disk(),
            Holder::Core(core) => core.disk(),
            Holder::Lent | Holder::Recalled | Holder::Dismissed | Holder::Lost => None,
        }
    }

    /// Returns the state of the device, which must have parked.
    pub(crate) fn save(&self) -> Result<VirtioDeviceState, DeviceLostError> {
        let (backend, core) = match &self.holder {
            Holder::Backend(backend) => (backend.save(), None),
            Holder::Core(core) => {
                let (backend, core) = core.save();
                // A device that has failed is only good for a reset.
                (backend, self.transport.is_working().then_some(core))
            }
            Holder::Lent | Holder::Recalled | Holder::Dismissed | Holder::Lost => {
                return Err(DeviceLostError(self.path));
            }
        };
        Ok(VirtioDeviceState {
            transport: self.transport.clone(),
            backend,
            core,
        })
    }

    /// Has a new device go on from `saved`, once it gets a target.
    pub(crate) fn restore(&mut self, saved: VirtioDeviceState) -> Result<(), RestoreVirtioError> {
        self.transport = self.transport.clone().with_saved(saved.transport)?;
        let Holder::Backend(mut backend) = std::mem::replace(&mut self.holder, Holder::Lost) else {
            unreachable!("a new device has a backend");
        };
        backend.restore(&saved.backend)?;
        self.holder = match (saved.core, self.transport.activation()) {
            (Some(saved), Ok(activation)) if self.transport.is_working() => {
                let core = self.new_core(backend, &activation);
                let mut core = core.map_err(|(_, error)| error)?;
                core.restore(&saved)?;
                Holder::Core(Box::new(core))
            }
            (None, _) if !self.transport.is_working() => Holder::Backend(backend),
            _ => return Err(RestoreVirtioError::Inconsistent),
        };
        Ok(())
    }

    /// Does what a reset of the PCI function does to the device behind it.
    pub(crate) fn reset(&mut self) {
        if let Some(effect) = self.transport.reset() {
            self.apply(effect);
        }
        self.settle();
    }

    /// Has the worker serve the device, let go of it, or exit.
    pub(crate) fn set_target(&mut self, target: RunTarget) {
        self.target = target;
        self.settle();
    }

    /// Returns the round of parking that the device was told to take part in, if it has parked.
    /// From then on it stays parked until it gets another target.
    pub(crate) fn parked(&self) -> Option<ParkEpoch> {
        match self.target {
            RunTarget::Park(epoch) if self.holder.is_home() => Some(epoch),
            RunTarget::Run(_) | RunTarget::Park(_) | RunTarget::Exit => None,
        }
    }

    /// Takes note of what the worker of this device reports.
    pub(crate) fn on_report(&mut self, report: WorkerReport) {
        match report {
            WorkerReport::Failed { error, .. } => {
                warn!("The {} at {} stops: {error}", self.kind, self.path);
                self.fail();
            }
            WorkerReport::Returned { core, .. } => self.holder = Holder::Core(core),
            WorkerReport::Exited { panicked, .. } => {
                // Otherwise it was told to exit.
                if panicked {
                    error!(
                        "The {} at {} is lost: its worker panicked",
                        self.kind, self.path
                    );
                }
                self.holder = Holder::Lost;
                if self.transport.is_working() {
                    self.fail();
                }
            }
        }
        self.settle();
    }

    fn apply(&mut self, effect: Effect) {
        match effect {
            Effect::Activate(activation) => self.assemble(&activation),
            // The transport remembers that it is resetting.
            Effect::Reset => {}
            Effect::Notify(_) => self.worker.ring_doorbell(),
            Effect::ConfigChanged { vector } => {
                if let Some(interrupt) = self.interrupts.get(usize::from(vector)) {
                    let _ = interrupt.write(1);
                }
            }
        }
    }

    /// Makes every move that is due.
    fn settle(&mut self) {
        while let Some(next) = custody::next_move(self.target, &self.holder, self.demand()) {
            // `Lost` stands in until the move has decided on the next holder.
            let holder = std::mem::replace(&mut self.holder, Holder::Lost);
            self.holder = match (next, holder) {
                (Move::Lend, Holder::Core(core)) => {
                    self.worker.activate(core);
                    Holder::Lent
                }
                (Move::Recall, Holder::Lent) => {
                    self.worker.recall();
                    Holder::Recalled
                }
                (Move::TakeApart, Holder::Core(core)) => Holder::Backend(core.into_backend()),
                (Move::Dismiss, holder) => {
                    self.worker.exit(match holder {
                        Holder::Backend(backend) => Some(Box::new(backend)),
                        Holder::Core(core) => Some(Box::new(core.into_backend())),
                        Holder::Lent | Holder::Recalled | Holder::Dismissed | Holder::Lost => None,
                    });
                    Holder::Dismissed
                }
                (Move::FinishReset, holder) => {
                    self.transport.finish_reset();
                    holder
                }
                (Move::Lend | Move::Recall | Move::TakeApart, _) => {
                    unreachable!("{next:?} is due only when it is possible")
                }
            };
        }
    }

    fn demand(&self) -> Demand {
        if self.transport.is_resetting() {
            Demand::Reset
        } else if self.transport.is_working() {
            Demand::Service
        } else {
            Demand::Nothing
        }
    }

    /// Makes the core of a device that the driver starts.
    fn assemble(&mut self, activation: &Activation) {
        let backend = match std::mem::replace(&mut self.holder, Holder::Lost) {
            Holder::Backend(backend) => backend,
            // The worker is gone or about to go.
            other => {
                self.holder = other;
                self.fail();
                return;
            }
        };
        match self.new_core(backend, activation) {
            Ok(core) => self.holder = Holder::Core(Box::new(core)),
            Err((backend, error)) => {
                warn!("The {} at {} cannot start: {error}", self.kind, self.path);
                self.holder = Holder::Backend(backend);
                self.fail();
            }
        }
    }

    fn new_core(
        &self,
        backend: Backend,
        activation: &Activation,
    ) -> Result<Core, (Backend, StartError)> {
        let interrupts = activation.queues.iter().map(|queue| {
            let vector = queue.as_ref()?.vector?;
            self.interrupts.get(usize::from(vector))
        });
        let interrupts = interrupts
            .map(|interrupt| interrupt.map(EventFd::try_clone).transpose())
            .collect();
        let interrupts = match interrupts {
            Ok(interrupts) => interrupts,
            Err::<_, io::Error>(error) => return Err((backend, error.into())),
        };
        Core::new(backend, activation, interrupts, Arc::clone(&self.memory))
            .map_err(|(backend, error)| (backend, error.into()))
    }

    fn fail(&mut self) {
        if let Some(effect) = self.transport.fail() {
            self.apply(effect);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use memory::{HostMemory, LeaseTable, QsbrDomain, ViewSnapshot};
    use primitive::{DevFn, Gpa};
    use tokio::sync::mpsc;
    use virtio::BlockBackend;

    use super::*;
    use crate::arch::x86_64::memory::plan_guest_ram;
    use crate::host::HostCapabilities;
    use crate::worker;

    // Offsets of the common configuration registers used here, and of the doorbell.
    const DRIVER_FEATURE_SELECT: u64 = 0x08;
    const DRIVER_FEATURE: u64 = 0x0c;
    const STATUS: u64 = 0x14;
    const QUEUE_SIZE: u64 = 0x18;
    const QUEUE_VECTOR: u64 = 0x1a;
    const QUEUE_ENABLE: u64 = 0x1c;
    const QUEUE_ADDRESSES: [(u64, u32); 3] = [(0x20, 0x1000), (0x28, 0x2000), (0x30, 0x3000)];
    const DOORBELL: u64 = 0x3000;

    const NEEDS_RESET: u8 = 64;
    const STATUS_BYTE: u32 = 0x4100;

    /// A disk whose worker runs, and the driver's side of it.
    struct Fixture {
        disk: VirtioDevice,
        reports: mpsc::Receiver<WorkerReport>,
        thread: JoinHandle<()>,
        /// Blocks when read until the disk interrupts.
        interrupt: EventFd,
        host_mem: HostMemory,
    }

    impl Fixture {
        fn new(test: &str) -> Self {
            let file = std::env::temp_dir().join(format!("dbe-disk-{}-{test}", std::process::id()));
            fs::write(&file, [7; 512]).unwrap();
            let backend = Backend::Block(BlockBackend::open(&file, false, "disk").unwrap());
            fs::remove_file(&file).unwrap();

            let size = 128 << 20;
            let map = plan_guest_ram(size, HostCapabilities::probe().page_size).unwrap();
            let mut host_mem = HostMemory::new(size).unwrap();
            host_mem.realize(&map).unwrap();
            let snapshot = ViewSnapshot::build(
                0,
                &map,
                &host_mem,
                &[],
                &BTreeSet::new(),
                &mut LeaseTable::new(),
                &BTreeMap::new(),
            );
            let memory = Arc::new(ViewCell::new(Box::new(snapshot.unwrap())));

            Self::with_memory(backend, host_mem, memory)
        }

        /// A disk that has not been used yet, with the memory and the file of this one, which it
        /// takes the place of.
        fn replace(self) -> Self {
            let Self {
                mut disk,
                thread,
                host_mem,
                ..
            } = self;
            let memory = Arc::clone(&disk.memory);
            let holder = std::mem::replace(&mut disk.holder, Holder::Lost);
            // Its queue is that of the old disk until it is taken apart.
            let backend = match holder {
                Holder::Backend(backend) => backend,
                Holder::Core(core) => core.into_backend(),
                _ => panic!("the disk has parked"),
            };
            disk.worker.exit(None);
            thread.join().unwrap();
            Self::with_memory(backend, host_mem, memory)
        }

        fn with_memory(backend: Backend, host_mem: HostMemory, memory: Arc<ViewCell>) -> Self {
            let path = FunctionPath::on_root_bus(DevFn::new(1, 0).unwrap());
            let (handle, worker) =
                worker::new_worker(path, DeviceKind::Block, Arc::new(QsbrDomain::new(1))).unwrap();
            let interrupt = EventFd::new(0).unwrap();
            let transport = Transport::new(backend.description());
            let interrupts = vec![interrupt.try_clone().unwrap()];
            let (sender, reports) = mpsc::channel(worker::REPORTS_PER_WORKER);
            Self {
                disk: VirtioDevice::new(path, transport, backend, interrupts, memory, handle),
                reports,
                thread: worker.spawn(sender).unwrap(),
                interrupt,
                host_mem,
            }
        }

        fn write_memory(&self, addr: u32, data: &[u8]) {
            let hva = self.host_mem.hva(Gpa::new(addr.into())).unwrap();
            for (i, &byte) in data.iter().enumerate() {
                // SAFETY: The tests only use addresses in RAM, which stays mapped.
                unsafe { hva.as_ptr().add(i).write_volatile(byte) };
            }
        }

        fn read_memory(&self, addr: u32) -> u8 {
            let hva = self.host_mem.hva(Gpa::new(addr.into())).unwrap();
            // SAFETY: As in `write_memory`.
            unsafe { hva.as_ptr().read_volatile() }
        }

        fn status(&self) -> u8 {
            let mut status = [0];
            self.disk.read(STATUS, &mut status);
            status[0]
        }

        /// Sets the disk up with an empty queue.
        fn start(&mut self) {
            for (addr, len) in [(0x1000, 64), (0x2000, 64), (0x3000, 256)] {
                self.write_memory(addr, &vec![0; len]);
            }
            // `VIRTIO_F_VERSION_1`.
            self.disk.write(DRIVER_FEATURE_SELECT, &[1, 0, 0, 0]);
            self.disk.write(DRIVER_FEATURE, &[1, 0, 0, 0]);
            self.disk.write(STATUS, &[0b1011]);
            self.disk.write(QUEUE_SIZE, &[16, 0]);
            self.disk.write(QUEUE_VECTOR, &[0, 0]);
            for (register, address) in QUEUE_ADDRESSES {
                self.disk.write(register, &address.to_le_bytes());
            }
            self.disk.write(QUEUE_ENABLE, &[1, 0]);
            self.disk.write(STATUS, &[0b1111]);
            assert_eq!(self.status(), 0b1111);
        }

        /// Submits the first request since [`Self::start`], a flush whose header has `header_len`
        /// bytes.
        fn submit_flush(&mut self, header_len: u8) {
            self.write_memory(0x4000, &[4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            self.write_memory(STATUS_BYTE, &[0xaa]);
            let mut descriptors = [0; 32];
            descriptors[0..4].copy_from_slice(&0x4000_u32.to_le_bytes());
            descriptors[8] = header_len;
            // The next one follows, at index 1.
            descriptors[12] = 1;
            descriptors[14] = 1;
            descriptors[16..20].copy_from_slice(&STATUS_BYTE.to_le_bytes());
            descriptors[24] = 1;
            // The device writes this one.
            descriptors[28] = 2;
            self.write_memory(0x1000, &descriptors);
            self.write_memory(0x2002, &[1, 0]);
            self.disk.write(DOORBELL, &[0, 0]);
        }

        fn next_report(&mut self) {
            let report = self.reports.blocking_recv().unwrap();
            self.disk.on_report(report);
        }
    }

    #[test]
    fn a_disk_works_again_after_each_reset() {
        let mut fixture = Fixture::new("reset");
        for by_port in [false, true, false] {
            fixture.start();
            fixture.submit_flush(16);
            assert_eq!(fixture.interrupt.read().unwrap(), 1);
            assert_eq!(fixture.read_memory(STATUS_BYTE), 0);

            // The driver does this, or a port resets the function.
            if by_port {
                fixture.disk.reset();
            } else {
                fixture.disk.write(STATUS, &[0]);
            }
            assert_ne!(fixture.status(), 0);
            fixture.next_report();
            assert_eq!(fixture.status(), 0);
        }
        fixture.disk.set_target(RunTarget::Exit);
        fixture.thread.join().unwrap();
    }

    #[test]
    fn a_driver_that_breaks_the_rules_has_to_reset_the_disk() {
        let mut fixture = Fixture::new("rules");
        fixture.start();
        fixture.submit_flush(3);
        fixture.next_report();
        assert_ne!(fixture.status() & NEEDS_RESET, 0);

        fixture.disk.write(STATUS, &[0]);
        fixture.next_report();
        fixture.start();
        fixture.submit_flush(16);
        assert_eq!(fixture.interrupt.read().unwrap(), 1);

        // The worker exits even if the disk is in use.
        fixture.disk.set_target(RunTarget::Exit);
        fixture.thread.join().unwrap();
    }

    #[test]
    fn a_parked_disk_serves_nothing_until_it_runs_again() {
        let mut fixture = Fixture::new("park");
        let round = ParkEpoch::default().next();
        // A disk that is not in use has nothing to give up.
        fixture.disk.set_target(RunTarget::Park(round));
        assert_eq!(fixture.disk.parked(), Some(round));
        // One that the driver starts now stays parked.
        fixture.start();
        assert_eq!(fixture.disk.parked(), Some(round));
        fixture.submit_flush(16);
        thread::sleep(Duration::from_millis(50));
        assert_eq!(fixture.read_memory(STATUS_BYTE), 0xaa);

        fixture.disk.set_target(RunTarget::default());
        assert_eq!(fixture.interrupt.read().unwrap(), 1);
        assert_eq!(fixture.read_memory(STATUS_BYTE), 0);

        // Now the worker has to give it up first.
        let round = round.next();
        fixture.disk.set_target(RunTarget::Park(round));
        assert_eq!(fixture.disk.parked(), None);
        fixture.next_report();
        assert_eq!(fixture.disk.parked(), Some(round));
        // A parked disk is reset at once.
        fixture.disk.write(STATUS, &[0]);
        assert_eq!(fixture.status(), 0);
        fixture.disk.set_target(RunTarget::Exit);
        fixture.thread.join().unwrap();
    }

    #[test]
    fn a_new_disk_goes_on_where_the_old_one_was() {
        let round = ParkEpoch::default().next();
        let mut fixture = Fixture::new("save");
        let disk = |fixture: Fixture, is_working: bool| {
            let saved = fixture.disk.save().unwrap();
            assert_eq!(saved.core.is_some(), is_working);
            let mut new = fixture.replace();
            new.disk.restore(saved.clone()).unwrap();
            new.disk.set_target(RunTarget::Park(round));
            assert_eq!(new.disk.save().unwrap(), saved);
            new
        };
        // Not in use, and then with one request done and another one to do.
        fixture.disk.set_target(RunTarget::Park(round));
        fixture = disk(fixture, false);
        fixture.disk.set_target(RunTarget::default());
        fixture.start();
        fixture.submit_flush(16);
        assert_eq!(fixture.interrupt.read().unwrap(), 1);
        fixture.disk.set_target(RunTarget::Park(round));
        assert!(fixture.disk.save().is_err());
        fixture.next_report();
        fixture.write_memory(STATUS_BYTE, &[0xaa]);
        fixture.write_memory(0x2002, &[2, 0]);
        fixture = disk(fixture, true);
        fixture.disk.set_target(RunTarget::default());
        assert_eq!(fixture.interrupt.read().unwrap(), 1);
        assert_eq!(fixture.read_memory(STATUS_BYTE), 0);

        // Failed, which leaves it waiting for a reset.
        fixture.write_memory(0x1008, &[3]);
        fixture.write_memory(0x2002, &[3, 0]);
        fixture.disk.write(DOORBELL, &[0, 0]);
        fixture.next_report();
        fixture.disk.set_target(RunTarget::Park(round));
        fixture.next_report();
        fixture = disk(fixture, false);
        assert_ne!(fixture.status() & NEEDS_RESET, 0);
        fixture.disk.set_target(RunTarget::default());
        fixture.disk.write(STATUS, &[0]);
        fixture.start();
        fixture.submit_flush(16);
        assert_eq!(fixture.interrupt.read().unwrap(), 1);
        fixture.disk.set_target(RunTarget::Exit);
        fixture.thread.join().unwrap();
    }

    #[test]
    fn one_answer_of_the_worker_does_for_everything_that_waits_for_it() {
        let mut fixture = Fixture::new("overlap");
        let round = ParkEpoch::default().next();

        // A pause that is called off before the worker has answered.
        fixture.start();
        fixture.disk.set_target(RunTarget::Park(round));
        fixture.disk.set_target(RunTarget::default());
        fixture.next_report();
        fixture.submit_flush(16);
        assert_eq!(fixture.interrupt.read().unwrap(), 1);

        // A pause, and a reset that comes to it.
        fixture.disk.set_target(RunTarget::Park(round.next()));
        fixture.disk.write(STATUS, &[0]);
        assert_ne!(fixture.status(), 0);
        fixture.next_report();
        assert_eq!(fixture.status(), 0);
        assert_eq!(fixture.disk.parked(), Some(round.next()));

        // A pause and a stop: the worker gets the backend back.
        fixture.disk.set_target(RunTarget::default());
        fixture.start();
        fixture.disk.set_target(RunTarget::Park(round));
        fixture.disk.set_target(RunTarget::Exit);
        fixture.next_report();
        assert!(matches!(fixture.disk.holder, Holder::Dismissed));
        fixture.thread.join().unwrap();
    }

    #[test]
    fn a_disk_without_its_worker_can_be_reset_but_not_used() {
        let mut fixture = Fixture::new("lost");
        fixture.start();
        fixture.disk.set_target(RunTarget::Exit);
        // The driver resets the disk before `vmm-main` learns that the worker is gone.
        fixture.disk.write(STATUS, &[0]);
        fixture.next_report();
        assert_eq!(fixture.status(), 0);

        // Not `start`, which expects the disk to work.
        fixture.disk.write(DRIVER_FEATURE_SELECT, &[1, 0, 0, 0]);
        fixture.disk.write(DRIVER_FEATURE, &[1, 0, 0, 0]);
        fixture.disk.write(STATUS, &[0b1111]);
        assert_ne!(fixture.status() & NEEDS_RESET, 0);
        fixture.disk.write(STATUS, &[0]);
        assert_eq!(fixture.status(), 0);
    }
}
