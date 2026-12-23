//! Console device (Virtio 1.4, 5.3) with one port.

use std::io::{self, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::Arc;

use memory::{QsbrReader, ViewCell, ViewGuard};
use primitive::{Blob, Gpa};
use rustix::event::{self, PollFd, PollFlags, Timespec};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use vmm_sys_util::eventfd::EventFd;

use crate::chain::{Chain, split_at, total_len};
use crate::device::{DeviceError, Progress};
use crate::queue::{DeviceQueue, QueuePosition};
use crate::transport::{Activation, DeviceDescription, DeviceKind, FEATURE_EVENT_IDX};

const QUEUE_SIZE: u16 = 64;

// Queues of port 0.
const RECEIVE: u16 = 0;
const TRANSMIT: u16 = 1;

/// Bytes read ahead from the host.
const INPUT_SIZE: usize = 4096;
/// Bytes of output handled at a time, because a chain may have any length.
const OUTPUT_SIZE: usize = 64 << 10;

/// The host side of a console.
pub struct ConsoleBackend {
    /// `None` if there is no input, or none anymore.
    input: Option<OwnedFd>,
    /// Input the guest has not taken yet.
    received: Vec<u8>,
    output: Box<dyn Write + Send>,
}

impl ConsoleBackend {
    /// Nobody else may read from `input`, or a read could block although there was something to
    /// read. `output` must not block.
    pub fn new(input: Option<OwnedFd>, output: Box<dyn Write + Send>) -> Self {
        Self {
            input,
            received: Vec::new(),
            output,
        }
    }

    pub(crate) fn description() -> DeviceDescription {
        DeviceDescription {
            kind: DeviceKind::Console,
            features: FEATURE_EVENT_IDX,
            queue_sizes: vec![QUEUE_SIZE; 2],
            // It would hold the window size and the number of ports, for features not offered.
            config: Vec::new(),
        }
    }

    /// Returns the input the guest has not taken yet.
    pub(crate) fn received(&self) -> Blob {
        self.received.as_slice().into()
    }

    /// Has the guest take `received` before any other input.
    pub(crate) fn set_received(&mut self, received: &Blob) {
        self.received = received.as_slice().to_vec();
    }

    pub(crate) fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }

    /// Reads ahead if the guest has taken all input so far and there is more.
    fn read_ahead(&mut self) {
        if !self.received.is_empty() {
            return;
        }
        let Some(input) = &self.input else {
            return;
        };
        let mut fds = [PollFd::new(input, PollFlags::IN)];
        // Only an interruption makes this fail, and then the caller tries again.
        if event::poll(&mut fds, Some(&Timespec::default())) != Ok(1) {
            return;
        }
        let mut buffer = [0; INPUT_SIZE];
        match rustix::io::read(input, &mut buffer) {
            Ok(len @ 1..) => self.received.extend_from_slice(&buffer[..len]),
            Err(Errno::INTR | Errno::AGAIN) => {}
            // The end of the input, or it is broken. Output still works.
            Ok(0) | Err(_) => self.input = None,
        }
    }
}

/// How far a console is with its queues.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ConsolePosition {
    receive: QueuePosition,
    transmit: QueuePosition,
    /// What is taken from `transmit` but not printed yet.
    pending: Option<Pending>,
}

/// Everything it takes to serve a console.
pub struct ConsoleCore {
    backend: ConsoleBackend,
    receive: DeviceQueue,
    transmit: Transmitter,
    memory: Arc<ViewCell>,
}

impl ConsoleCore {
    /// Combines `backend` with what the driver set up, unless there is something wrong with that.
    /// `interrupts` is what to signal after using buffers for input and for output.
    pub(crate) fn new(
        backend: ConsoleBackend,
        activation: &Activation,
        interrupts: [Option<EventFd>; 2],
        memory: Arc<ViewCell>,
    ) -> Result<Self, (ConsoleBackend, DeviceError)> {
        let [receive, transmit] = interrupts;
        let queues = DeviceQueue::new(activation, RECEIVE, receive)
            .and_then(|receive| Ok((receive, DeviceQueue::new(activation, TRANSMIT, transmit)?)));
        match queues {
            Ok((receive, transmit)) => Ok(Self {
                backend,
                receive,
                transmit: Transmitter {
                    queue: transmit,
                    pending: None,
                },
                memory,
            }),
            Err(error) => Err((backend, error)),
        }
    }

    pub(crate) fn position(&self) -> ConsolePosition {
        ConsolePosition {
            receive: self.receive.position(),
            transmit: self.transmit.queue.position(),
            pending: self.transmit.pending.clone(),
        }
    }

    pub(crate) fn set_position(&mut self, position: ConsolePosition) {
        self.receive.set_position(position.receive);
        self.transmit.queue.set_position(position.transmit);
        self.transmit.pending = position.pending;
    }

    pub(crate) fn backend(&self) -> &ConsoleBackend {
        &self.backend
    }

    pub(crate) fn into_backend(self) -> ConsoleBackend {
        self.backend
    }

    /// Returns the input to wait for. Until the guest takes what was read ahead, there is none.
    pub(crate) fn input(&self) -> Option<BorrowedFd<'_>> {
        let input = self.backend.input.as_ref()?;
        self.backend.received.is_empty().then(|| input.as_fd())
    }

    /// Handles some output and some input, so that neither keeps the other waiting.
    pub(crate) fn serve_next(
        &mut self,
        reader: QsbrReader,
    ) -> (QsbrReader, Result<Progress, DeviceError>) {
        self.backend.read_ahead();

        let mut online = reader.online();
        let view = online.view(&self.memory);
        let transmitted = self.transmit.next(&view);
        let received = receive(&mut self.receive, &mut self.backend.received, &view);
        let reader = online.offline();

        let output = match transmitted {
            Ok(output) => output,
            Err(error) => return (reader, Err(error)),
        };
        if let Ok(output) = &output {
            // Whoever is behind `output` reports its errors.
            let _ = self.backend.output.write_all(output);
        }
        let progress = received.map(|received| match (output, received) {
            (Err(Progress::Idle), Progress::Idle) => Progress::Idle,
            _ => Progress::Served,
        });
        (reader, progress)
    }
}

/// Takes what the guest prints out of its memory, piece by piece.
struct Transmitter {
    queue: DeviceQueue,
    pending: Option<Pending>,
}

/// The rest of a chain the guest prints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Pending {
    head: u16,
    buffers: Vec<(Gpa, usize)>,
}

impl Transmitter {
    /// Returns the next piece, or finds out what else there is to do.
    fn next(&mut self, view: &ViewGuard<'_>) -> Result<Result<Vec<u8>, Progress>, DeviceError> {
        let Pending { head, buffers } = match self.pending.take() {
            Some(pending) => pending,
            None => match self.queue.take(view)? {
                Ok(Chain { head, buffers }) if buffers.writable.is_empty() => Pending {
                    head,
                    buffers: buffers.readable,
                },
                Ok(Chain { head, .. }) => return Err(DeviceError::Chain { head }),
                Err(progress) => return Ok(Err(progress)),
            },
        };
        let mut output = vec![0; total_len(&buffers).min(OUTPUT_SIZE)];
        let (now, later) = split_at(buffers, output.len()).ok_or(DeviceError::Chain { head })?;
        let mut rest = output.as_mut_slice();
        for (addr, len) in now {
            let (part, tail) = rest.split_at_mut(len);
            view.read(addr, part).map_err(DeviceError::Buffer)?;
            rest = tail;
        }
        if later.is_empty() {
            self.queue.complete(view, head, 0)?;
        } else {
            let buffers = later;
            self.pending = Some(Pending { head, buffers });
        }
        Ok(Ok(output))
    }
}

/// Moves as much of `input` as fits into the next buffers of the guest.
fn receive(
    queue: &mut DeviceQueue,
    input: &mut Vec<u8>,
    view: &ViewGuard<'_>,
) -> Result<Progress, DeviceError> {
    if input.is_empty() {
        return Ok(Progress::Idle);
    }
    let Chain { head, buffers } = match queue.take(view)? {
        Ok(chain) => chain,
        Err(progress) => return Ok(progress),
    };
    if !buffers.readable.is_empty() || buffers.writable.is_empty() {
        return Err(DeviceError::Chain { head });
    }
    let mut rest = input.as_slice();
    for (addr, len) in buffers.writable {
        let (part, tail) = rest.split_at(len.min(rest.len()));
        if part.is_empty() {
            break;
        }
        view.write(addr, part).map_err(DeviceError::Buffer)?;
        rest = tail;
    }
    let written = input.len() - rest.len();
    queue.complete(view, head, written as u32)?;
    input.drain(..written);
    Ok(Progress::Served)
}

#[cfg(test)]
mod tests {
    use std::io::PipeWriter;
    use std::sync::{Mutex, PoisonError};

    use vmm_sys_util::eventfd::EFD_NONBLOCK;

    use super::*;
    use crate::device::{BackendState, Core};
    use crate::queue::QueueConfig;
    use crate::testing::GuestRam;
    use crate::transport::QueueSetup;

    /// Where the areas of each queue start, and how far apart they are.
    const QUEUES: [u64; 2] = [0x1000, 0x4000];
    const AREA: u64 = 0x1000;
    const DATA: u64 = 0x8000;
    const RAM_SIZE: u64 = 0x10000;

    const NEXT: u16 = 1;
    const WRITE: u16 = 2;

    #[derive(Clone, Default)]
    struct Output(Arc<Mutex<Vec<u8>>>);

    impl Output {
        fn take(&self) -> Vec<u8> {
            std::mem::take(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
        }
    }

    impl Write for Output {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A console and the driver's side of its queues.
    struct Fixture {
        ram: GuestRam,
        core: ConsoleCore,
        input: Option<PipeWriter>,
        output: Output,
        interrupts: [EventFd; 2],
        chains: [u16; 2],
    }

    impl Fixture {
        fn new() -> Self {
            let (reader, writer) = io::pipe().unwrap();
            let output = Output::default();
            let backend = ConsoleBackend::new(Some(reader.into()), Box::new(output.clone()));
            let ram = GuestRam::new();
            let interrupts = [(); 2].map(|()| EventFd::new(EFD_NONBLOCK).unwrap());
            Self {
                core: Self::core(backend, &interrupts, &ram),
                ram,
                input: Some(writer),
                output,
                interrupts,
                chains: [0; 2],
            }
        }

        fn core(backend: ConsoleBackend, interrupts: &[EventFd; 2], ram: &GuestRam) -> ConsoleCore {
            let queues = QUEUES.map(|start| {
                let [descriptors, available, used] =
                    [0, 1, 2].map(|area| (start + area * AREA).into());
                let config = QueueConfig::new(QUEUE_SIZE, QUEUE_SIZE, descriptors, available, used);
                Some(QueueSetup {
                    config: config.unwrap(),
                    vector: None,
                })
            });
            let activation = Activation {
                features: 0,
                queues: queues.to_vec(),
                config_vector: None,
            };
            let core = ConsoleCore::new(
                backend,
                &activation,
                interrupts
                    .each_ref()
                    .map(|interrupt| Some(interrupt.try_clone().unwrap())),
                Arc::clone(&ram.cell),
            );
            core.map_err(|(_, error)| error).unwrap()
        }

        fn write(&self, addr: u64, data: &[u8]) {
            let mut reader = self.ram.domain.register().unwrap().online();
            let view = reader.view(&self.ram.cell);
            view.write(addr.into(), data).unwrap();
        }

        fn read<const N: usize>(&self, addr: u64) -> [u8; N] {
            let mut data = [0; N];
            let mut reader = self.ram.domain.register().unwrap().online();
            let view = reader.view(&self.ram.cell);
            view.read(addr.into(), &mut data).unwrap();
            data
        }

        /// Makes a chain of `(addr, len, flags)` available. It uses the first descriptors, so the
        /// one before must have been used.
        fn submit(&mut self, queue: u16, descriptors: &[(u64, u32, u16)]) {
            let start = QUEUES[usize::from(queue)];
            for (index, &(addr, len, flags)) in descriptors.iter().enumerate() {
                let last = index + 1 == descriptors.len();
                let flags = if last { flags } else { flags | NEXT };
                let mut descriptor = [0; 16];
                descriptor[0..8].copy_from_slice(&addr.to_le_bytes());
                descriptor[8..12].copy_from_slice(&len.to_le_bytes());
                descriptor[12..14].copy_from_slice(&flags.to_le_bytes());
                descriptor[14..16].copy_from_slice(&(index as u16 + 1).to_le_bytes());
                self.write(start + 16 * index as u64, &descriptor);
            }
            let chains = &mut self.chains[usize::from(queue)];
            *chains += 1;
            let index = chains.to_le_bytes();
            self.write(start + AREA + 2, &index);
        }

        /// Returns how many chains of `queue` were used, and the bytes written to the last one.
        fn used(&self, queue: u16) -> (u16, u32) {
            let ring = QUEUES[usize::from(queue)] + 2 * AREA;
            let index = u16::from_le_bytes(self.read(ring + 2));
            let last = u64::from(index.wrapping_sub(1) % QUEUE_SIZE);
            (index, u32::from_le_bytes(self.read(ring + 8 + 8 * last)))
        }

        fn serve(&mut self) -> Result<Progress, DeviceError> {
            let reader = self.ram.domain.register().unwrap();
            self.core.serve_next(reader).1
        }

        fn serve_all(&mut self) {
            while self.serve().unwrap() == Progress::Served {}
        }
    }

    #[test]
    fn output_is_written_in_order() {
        let mut console = Fixture::new();
        assert_eq!(console.serve().unwrap(), Progress::Idle);
        console.write(DATA, b"hello, world");
        console.submit(
            TRANSMIT,
            &[(DATA + 7, 5, 0), (DATA + 5, 2, 0), (DATA, 5, 0)],
        );
        console.serve_all();
        assert_eq!(console.output.take(), b"world, hello");
        assert_eq!(console.used(TRANSMIT), (1, 0));
        assert_eq!(console.interrupts[1].read().unwrap(), 1);
        assert!(console.interrupts[0].read().is_err());
    }

    #[test]
    fn a_long_chain_does_not_keep_input_waiting() {
        let mut console = Fixture::new();
        // The same memory over and over, 4 MiB in total.
        console.submit(TRANSMIT, &[(0, RAM_SIZE as u32, 0); 64]);
        console.submit(RECEIVE, &[(DATA, 16, WRITE)]);
        console.input.as_mut().unwrap().write_all(b"^C").unwrap();
        assert_eq!(console.serve().unwrap(), Progress::Served);
        assert_eq!(console.used(TRANSMIT).0, 0);
        assert_eq!(console.used(RECEIVE), (1, 2));
        assert_eq!(console.read(DATA), *b"^C");

        console.serve_all();
        assert_eq!(console.used(TRANSMIT).0, 1);
        assert_eq!(console.output.take().len(), 64 * RAM_SIZE as usize);
    }

    #[test]
    fn a_new_console_goes_on_in_the_middle_of_input_and_output() {
        let mut console = Fixture::new();
        console.write(DATA, b"once");
        console.submit(TRANSMIT, &[(DATA, 4, 0)]);
        console.serve_all();
        console.submit(TRANSMIT, &[(0, RAM_SIZE as u32, 0); 3]);
        console.submit(RECEIVE, &[(DATA, 1, WRITE)]);
        console.input.as_mut().unwrap().write_all(b"^C").unwrap();
        console.serve().unwrap();
        assert_eq!(console.used(TRANSMIT).0, 1);
        assert_eq!(console.used(RECEIVE), (1, 1));
        console.output.take();

        let backend = ConsoleBackend::new(None, Box::new(console.output.clone()));
        let core = Fixture::core(backend, &console.interrupts, &console.ram);
        let old = Core::Console(std::mem::replace(&mut console.core, core));
        let (backend, core) = old.save();
        console.core.backend.set_received(&match backend {
            BackendState::Console { received } => received,
            BackendState::Block {} => panic!("this is a console"),
        });
        let mut new = Core::Console(console.core);
        new.restore(&core).unwrap();
        assert_eq!(new.save().1, core);
        let Core::Console(core) = new else {
            panic!("this is a console");
        };
        console.core = core;

        console.submit(RECEIVE, &[(DATA, 1, WRITE)]);
        console.serve_all();
        assert_eq!(console.used(TRANSMIT).0, 2);
        assert_eq!(console.output.take().len(), 2 * RAM_SIZE as usize);
        assert_eq!(console.used(RECEIVE), (2, 1));
        assert_eq!(console.read(DATA), *b"C");
    }

    #[test]
    fn input_waits_until_the_guest_has_room() {
        let mut console = Fixture::new();
        console
            .input
            .as_mut()
            .unwrap()
            .write_all(b"abcdef")
            .unwrap();
        console.serve_all();
        // There is no use in waiting for more.
        assert!(console.core.input().is_none());

        console.submit(RECEIVE, &[(DATA, 1, WRITE), (DATA + 0x100, 3, WRITE)]);
        console.serve_all();
        assert_eq!(console.used(RECEIVE), (1, 4));
        assert_eq!(console.read(DATA), *b"a");
        assert_eq!(console.read(DATA + 0x100), *b"bcd");
        assert_eq!(console.interrupts[0].read().unwrap(), 1);

        // The next buffer gets the rest.
        console.submit(RECEIVE, &[(DATA, 100, WRITE)]);
        console.serve_all();
        assert_eq!(console.used(RECEIVE), (2, 2));
        assert_eq!(console.read(DATA), *b"ef");
        assert!(console.core.input().is_some());
    }

    #[test]
    fn output_goes_on_after_the_input_has_ended() {
        let mut console = Fixture::new();
        console.input = None;
        console.serve_all();
        assert!(console.core.input().is_none());
        console.write(DATA, b"still here");
        console.submit(TRANSMIT, &[(DATA, 10, 0)]);
        console.serve_all();
        assert_eq!(console.output.take(), b"still here");
    }

    #[test]
    fn buffers_that_make_no_sense_stop_the_device() {
        let in_wrong_direction = [(TRANSMIT, WRITE), (RECEIVE, 0)];
        for (queue, flags) in in_wrong_direction {
            let mut console = Fixture::new();
            console.input.as_mut().unwrap().write_all(b"x").unwrap();
            console.submit(queue, &[(DATA, 1, flags)]);
            assert!(matches!(
                console.serve(),
                Err(DeviceError::Chain { head: 0 })
            ));
        }
        let mut console = Fixture::new();
        console.submit(TRANSMIT, &[(RAM_SIZE, 1, 0)]);
        assert!(matches!(console.serve(), Err(DeviceError::Buffer(_))));
        assert!(console.output.take().is_empty());
    }
}
