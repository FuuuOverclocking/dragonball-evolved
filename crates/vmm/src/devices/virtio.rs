//! `vmm-main`'s side of a virtio device: its registers, and who has its backend.

use std::io;
use std::sync::Arc;

use logger::{error, warn};
use memory::ViewCell;
use primitive::FunctionPath;
use virtio::{Activation, Backend, Core, DeviceKind, Effect, Transport};
use vmm_sys_util::eventfd::EventFd;

use crate::worker::{WorkerHandle, WorkerReport};

pub(crate) struct VirtioDevice {
    /// What the device is and where, for messages.
    kind: DeviceKind,
    path: FunctionPath,
    transport: Transport,
    backend: BackendOwner,
    /// What to signal for each MSI-X vector.
    interrupts: Vec<EventFd>,
    memory: Arc<ViewCell>,
    worker: WorkerHandle,
}

/// Who has the backend of a device.
enum BackendOwner {
    /// Nobody serves the device.
    Here(Backend),
    WithWorker,
    /// The worker is gone and took it along, so the device is broken for good.
    Lost,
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
            backend: BackendOwner::Here(backend),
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
    }

    /// Does what a reset of the PCI function does to the device behind it.
    pub(crate) fn reset(&mut self) {
        if let Some(effect) = self.transport.reset() {
            self.apply(effect);
        }
    }

    /// Has the worker exit, whatever it is doing.
    pub(crate) fn exit_worker(&self) {
        self.worker.exit();
    }

    /// Takes note of what the worker of this device reports.
    pub(crate) fn on_report(&mut self, report: WorkerReport) {
        match report {
            WorkerReport::Failed { error, .. } => {
                warn!("The {} at {} stops: {error}", self.kind, self.path);
                self.fail();
            }
            WorkerReport::Returned { backend, .. } => {
                self.backend = BackendOwner::Here(backend);
                self.transport.finish_reset();
            }
            WorkerReport::Exited { panicked, .. } => {
                // Otherwise it was told to exit.
                if panicked {
                    error!(
                        "The {} at {} is lost: its worker panicked",
                        self.kind, self.path
                    );
                }
                self.backend = BackendOwner::Lost;
                // Do not leave the driver waiting for a reset that nobody finishes.
                if self.transport.is_resetting() {
                    self.transport.finish_reset();
                } else {
                    self.fail();
                }
            }
        }
    }

    fn apply(&mut self, effect: Effect) {
        match effect {
            Effect::Activate(activation) => self.activate(&activation),
            Effect::Reset => match self.backend {
                BackendOwner::WithWorker => self.worker.reset(),
                BackendOwner::Here(_) | BackendOwner::Lost => self.transport.finish_reset(),
            },
            Effect::Notify(_) => self.worker.ring_doorbell(),
            Effect::ConfigChanged { vector } => {
                if let Some(interrupt) = self.interrupts.get(usize::from(vector)) {
                    let _ = interrupt.write(1);
                }
            }
        }
    }

    fn activate(&mut self, activation: &Activation) {
        let backend = match std::mem::replace(&mut self.backend, BackendOwner::WithWorker) {
            BackendOwner::Here(backend) => backend,
            other @ (BackendOwner::WithWorker | BackendOwner::Lost) => {
                self.backend = other;
                self.fail();
                return;
            }
        };
        let interrupts = activation.queues.iter().map(|queue| {
            let vector = queue.as_ref()?.vector?;
            self.interrupts.get(usize::from(vector))
        });
        let interrupts = interrupts
            .map(|interrupt| interrupt.map(EventFd::try_clone).transpose())
            .collect();
        let interrupts = match interrupts {
            Ok(interrupts) => interrupts,
            Err::<_, io::Error>(error) => {
                warn!("The {} at {} cannot start: {error}", self.kind, self.path);
                self.backend = BackendOwner::Here(backend);
                self.fail();
                return;
            }
        };
        match Core::new(backend, activation, interrupts, Arc::clone(&self.memory)) {
            Ok(core) => self.worker.activate(core),
            Err((backend, error)) => {
                warn!("The {} at {} cannot start: {error}", self.kind, self.path);
                self.backend = BackendOwner::Here(backend);
                self.fail();
            }
        }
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
    use std::thread::JoinHandle;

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
        fixture.disk.exit_worker();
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
        fixture.disk.exit_worker();
        fixture.thread.join().unwrap();
    }

    #[test]
    fn a_disk_without_its_worker_can_be_reset_but_not_used() {
        let mut fixture = Fixture::new("lost");
        fixture.start();
        fixture.disk.exit_worker();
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
