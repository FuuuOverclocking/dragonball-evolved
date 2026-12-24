//! Threads that serve devices, one for each.
//!
//! A worker holds nothing that lets it touch the guest until `vmm-main` lends it the [`Core`] of
//! its device, and returns the core only when it is asked to. `vmm-main` never waits for a worker:
//! it sends commands, and learns from reports what came of them. When it sends which command is up
//! to [`custody`](crate::devices::custody).

use std::io;
use std::ops::ControlFlow;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::sync::Arc;
use std::sync::mpsc::{self, TryRecvError};
use std::thread::{self, JoinHandle};

use logger::warn;
use memory::{QsbrDomain, QsbrReader};
use primitive::FunctionPath;
use rustix::event::{self, PollFd, PollFlags};
use rustix::io::Errno;
use tokio::sync::mpsc as reports;
use virtio::{Backend, Core, DeviceError, DeviceKind, Progress};
use vmm_sys_util::eventfd::{EFD_NONBLOCK, EventFd};

/// Unread reports the `vmm-main` channel has room for per worker: `Failed`, `Returned` and
/// `Exited`. A worker cannot have more, because after the first two it reports nothing until the
/// core is lent to it again.
pub(crate) const REPORTS_PER_WORKER: usize = 3;

enum Command {
    /// Serve the device. Only sent to a worker without a core.
    Activate(Box<Core>),
    /// Return the core. Only sent to a worker that has it.
    Return,
    /// Flush the backend and exit. The backend comes along if the worker does not have it.
    Exit(Option<Box<Backend>>),
}

/// What a worker tells `vmm-main`.
pub(crate) enum WorkerReport {
    /// The driver broke the rules. The worker does nothing until it is asked for the core.
    Failed {
        device: FunctionPath,
        error: DeviceError,
    },
    /// The worker no longer uses guest memory, as it was asked to.
    Returned {
        device: FunctionPath,
        core: Box<Core>,
    },
    Exited {
        device: FunctionPath,
        panicked: bool,
    },
}

impl WorkerReport {
    /// Returns the device whose worker this is from.
    pub(crate) fn device(&self) -> FunctionPath {
        match *self {
            Self::Failed { device, .. }
            | Self::Returned { device, .. }
            | Self::Exited { device, .. } => device,
        }
    }
}

/// `vmm-main`'s end of a worker.
pub(crate) struct WorkerHandle {
    commands: mpsc::Sender<Command>,
    /// Signalled after sending a command, for a worker that waits for the doorbell.
    wake: EventFd,
    doorbell: EventFd,
}

impl WorkerHandle {
    /// Lends `core` to the worker, which looks at the queues before it waits for the doorbell.
    pub(crate) fn activate(&self, core: Box<Core>) {
        self.send(Command::Activate(core));
    }

    /// Has the worker return the core that it has.
    pub(crate) fn recall(&self) {
        self.send(Command::Return);
    }

    /// Has the worker flush the backend and exit. `backend` is `None` if the worker has it.
    pub(crate) fn exit(&self, backend: Option<Box<Backend>>) {
        self.send(Command::Exit(backend));
    }

    /// Signals on this have the worker look at the queues, like [`Self::ring_doorbell`].
    pub(crate) fn doorbell(&self) -> &EventFd {
        &self.doorbell
    }

    /// Has the worker look at the queues.
    pub(crate) fn ring_doorbell(&self) {
        // Fails only if the worker has 2^64 notifications to look at already.
        let _ = self.doorbell.write(1);
    }

    fn send(&self, command: Command) {
        // Fails only if the worker is gone, which its last report tells.
        let _ = self.commands.send(command);
        let _ = self.wake.write(1);
    }
}

/// A worker whose thread has not been spawned yet.
pub(crate) struct Worker {
    device: FunctionPath,
    kind: DeviceKind,
    commands: mpsc::Receiver<Command>,
    wake: EventFd,
    doorbell: EventFd,
    domain: Arc<QsbrDomain>,
}

/// Creates the worker for `device`, which needs one of the reader slots of `domain`.
pub(crate) fn new_worker(
    device: FunctionPath,
    kind: DeviceKind,
    domain: Arc<QsbrDomain>,
) -> io::Result<(WorkerHandle, Worker)> {
    let (sender, receiver) = mpsc::channel();
    let wake = EventFd::new(EFD_NONBLOCK)?;
    let doorbell = EventFd::new(EFD_NONBLOCK)?;
    let handle = WorkerHandle {
        commands: sender,
        wake: wake.try_clone()?,
        doorbell: doorbell.try_clone()?,
    };
    let worker = Worker {
        device,
        kind,
        commands: receiver,
        wake,
        doorbell,
        domain,
    };
    Ok((handle, worker))
}

/// Reports the exit of the thread, however it ends.
struct ExitedGuard {
    device: FunctionPath,
    reports: reports::Sender<WorkerReport>,
}

impl Drop for ExitedGuard {
    fn drop(&mut self) {
        let _ = self.reports.blocking_send(WorkerReport::Exited {
            device: self.device,
            panicked: thread::panicking(),
        });
    }
}

impl Worker {
    pub(crate) fn device(&self) -> FunctionPath {
        self.device
    }

    pub(crate) fn spawn(
        self,
        reports: reports::Sender<WorkerReport>,
    ) -> io::Result<JoinHandle<()>> {
        let thread = match self.kind {
            DeviceKind::Block => &threads::DISK_WORKER,
            DeviceKind::Console => &threads::CONSOLE_WORKER,
        };
        thread.spawn_instance(self.device, move || {
            // Dropped last, when nothing here refers to guest memory anymore.
            let _exited = ExitedGuard {
                device: self.device,
                reports: reports.clone(),
            };
            self.run(&reports);
        })
    }

    fn run(self, reports: &reports::Sender<WorkerReport>) {
        let mut reader = self
            .domain
            .register()
            .expect("the domain has a slot for every worker");
        while let Ok(command) = self.commands.recv() {
            match command {
                Command::Activate(core) => match self.serve(core, reader, reports) {
                    ControlFlow::Continue(offline) => reader = offline,
                    ControlFlow::Break(()) => return,
                },
                Command::Return => unreachable!("vmm-main has the core already"),
                Command::Exit(backend) => {
                    if let Some(backend) = backend {
                        self.flush(*backend);
                    }
                    return;
                }
            }
        }
    }

    /// Serves the device until the core has to be returned, or breaks if the worker has to exit.
    fn serve(
        &self,
        mut core: Box<Core>,
        mut reader: QsbrReader,
        reports: &reports::Sender<WorkerReport>,
    ) -> ControlFlow<(), QsbrReader> {
        // Nothing uses guest memory when the loop gets here, so the device can be given up.
        loop {
            match self.commands.try_recv() {
                Ok(command) => return self.finish(command, core, reader, reports),
                Err(TryRecvError::Disconnected) => return ControlFlow::Break(()),
                Err(TryRecvError::Empty) => {}
            }
            let result;
            (reader, result) = core.serve_next(reader);
            match result {
                Ok(Progress::Served) => {}
                Ok(Progress::Idle) => self.wait(core.input()),
                Err(error) => {
                    let device = self.device;
                    let _ = reports.blocking_send(WorkerReport::Failed { device, error });
                    return match self.commands.recv() {
                        Ok(command) => self.finish(command, core, reader, reports),
                        Err(_) => ControlFlow::Break(()),
                    };
                }
            }
        }
    }

    /// Does what `command` says about a device that is being served.
    fn finish(
        &self,
        command: Command,
        core: Box<Core>,
        reader: QsbrReader,
        reports: &reports::Sender<WorkerReport>,
    ) -> ControlFlow<(), QsbrReader> {
        match command {
            Command::Activate(_) => unreachable!("the worker has the core already"),
            Command::Return => {
                let device = self.device;
                let _ = reports.blocking_send(WorkerReport::Returned { device, core });
                ControlFlow::Continue(reader)
            }
            Command::Exit(_) => {
                self.flush(core.into_backend());
                ControlFlow::Break(())
            }
        }
    }

    fn flush(&self, mut backend: Backend) {
        if let Err(error) = backend.flush() {
            warn!(
                "Failed to flush the {} at {}: {error}",
                self.kind, self.device
            );
        }
    }

    /// Waits for the doorbell, a command or `input`.
    fn wait(&self, input: Option<BorrowedFd<'_>>) {
        // SAFETY: `self` keeps both descriptors open for as long as it is borrowed.
        let [doorbell, wake] = [&self.doorbell, &self.wake]
            .map(|eventfd| unsafe { BorrowedFd::borrow_raw(eventfd.as_raw_fd()) });
        // If there is no input, the doorbell takes its place.
        let mut fds = [doorbell, wake, input.unwrap_or(doorbell)]
            .map(|fd| PollFd::from_borrowed_fd(fd, PollFlags::IN));
        match event::poll(&mut fds, None) {
            Ok(_) | Err(Errno::INTR) => {}
            Err(error) => panic!("poll open file descriptors: {error}"),
        }
        // Whatever arrives from here on is seen by the next poll, and what arrived before by the
        // caller, who looks at the commands and the device again.
        let _ = self.doorbell.read();
        let _ = self.wake.read();
    }
}
