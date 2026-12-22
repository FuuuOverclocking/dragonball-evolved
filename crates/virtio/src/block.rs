//! Block device (Virtio 1.4, 5.2) backed by a file, with synchronous I/O.

use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom};
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::path::Path;
use std::sync::Arc;

use memory::{AccessError, GuestReadLease, GuestWriteLease, QsbrReader, ViewCell, ViewGuard};
use primitive::Gpa;
use virtio_queue::desc::split::Descriptor;
use virtio_queue::{Queue, QueueOwnedT, QueueT};
use vmm_sys_util::eventfd::EventFd;

use crate::file_io;
use crate::transport::{Activation, DeviceDescription, DeviceKind};

const SECTOR_SIZE: u64 = 512;
const QUEUE_SIZE: u16 = 256;
/// Descriptors of a request that hold data: all but the ones for its header and its status.
const MAX_SEGMENTS: u32 = QUEUE_SIZE as u32 - 2;

const FEATURE_SEG_MAX: u64 = 1 << 2;
const FEATURE_READ_ONLY: u64 = 1 << 5;
const FEATURE_FLUSH: u64 = 1 << 9;
const FEATURE_EVENT_IDX: u64 = 1 << 29;

// Request types (5.2.6).
const TYPE_IN: u32 = 0;
const TYPE_OUT: u32 = 1;
const TYPE_FLUSH: u32 = 4;
const TYPE_GET_ID: u32 = 8;

const HEADER_SIZE: usize = 16;
const ID_SIZE: usize = 20;

/// Outcome of a request, as the driver reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Ok = 0,
    IoError = 1,
    Unsupported = 2,
}

/// The file behind a disk.
#[derive(Debug)]
pub struct BlockBackend {
    file: File,
    sectors: u64,
    read_only: bool,
    id: [u8; ID_SIZE],
    /// Whether there were writes since the last flush.
    unflushed: bool,
}

impl BlockBackend {
    /// Opens the regular file or block device at `path`. The guest can read `id`, of which only
    /// the first 20 bytes fit.
    pub fn open(path: &Path, read_only: bool, id: &str) -> io::Result<Self> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(!read_only)
            // Do not wait for the other end if this is a FIFO. Files and disks ignore it.
            .custom_flags(libc::O_NONBLOCK)
            .open(path)?;
        let kind = file.metadata()?.file_type();
        if !kind.is_file() && !kind.is_block_device() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "neither a regular file nor a block device",
            ));
        }
        let sectors = file.seek(SeekFrom::End(0))? / SECTOR_SIZE;

        let mut id_bytes = [0; ID_SIZE];
        for (byte, &value) in id_bytes.iter_mut().zip(id.as_bytes()) {
            *byte = value;
        }
        Ok(Self {
            file,
            sectors,
            read_only,
            id: id_bytes,
            unflushed: false,
        })
    }

    /// Describes the device for a [`Transport`](crate::Transport).
    pub fn description(&self) -> DeviceDescription {
        let mut features = FEATURE_SEG_MAX | FEATURE_FLUSH | FEATURE_EVENT_IDX;
        if self.read_only {
            features |= FEATURE_READ_ONLY;
        }
        // `struct virtio_blk_config` up to `seg_max`.
        let mut config = vec![0; 16];
        config[0..8].copy_from_slice(&self.sectors.to_le_bytes());
        config[12..16].copy_from_slice(&MAX_SEGMENTS.to_le_bytes());
        DeviceDescription {
            kind: DeviceKind::Block,
            features,
            queue_sizes: vec![QUEUE_SIZE],
            config,
        }
    }

    /// Makes completed writes durable, if there are any that are not yet.
    pub fn flush(&mut self) -> io::Result<()> {
        if self.unflushed {
            self.file.sync_data()?;
            self.unflushed = false;
        }
        Ok(())
    }

    /// Returns `None` if there is no room for the header or the status, so that the driver cannot
    /// even be told what is wrong.
    fn parse(&self, view: &ViewGuard<'_>, head: u16, buffers: Buffers) -> Option<Request> {
        let (header_buffers, output) = split_at(buffers.readable, HEADER_SIZE)?;
        let data_len = total_len(&buffers.writable).checked_sub(1)?;
        let (input, status) = split_at(buffers.writable, data_len)?;
        let &[(status_addr, _)] = status.as_slice() else {
            return None;
        };

        let mut header = [0; HEADER_SIZE];
        let mut rest = header.as_mut_slice();
        for (addr, len) in header_buffers {
            let (part, tail) = rest.split_at_mut(len);
            view.read(addr, part).ok()?;
            rest = tail;
        }
        Some(Request {
            head,
            data_len,
            status_addr,
            work: self.plan(view, header, &input, &output),
        })
    }

    /// Decides what I/O a request takes, if any.
    fn plan(
        &self,
        view: &ViewGuard<'_>,
        header: [u8; HEADER_SIZE],
        input: &[(Gpa, usize)],
        output: &[(Gpa, usize)],
    ) -> Result<Option<Work>, Status> {
        let [t0, t1, t2, t3, _, _, _, _, sector @ ..] = header;
        let sector = u64::from_le_bytes(sector);
        let io_error = |_: AccessError| Status::IoError;
        let work = match u32::from_le_bytes([t0, t1, t2, t3]) {
            TYPE_IN => Work::Read {
                offset: self.offset(sector, input)?,
                memory: view.lease_write(input).map_err(io_error)?,
            },
            TYPE_OUT if self.read_only => return Err(Status::IoError),
            TYPE_OUT => Work::Write {
                offset: self.offset(sector, output)?,
                memory: view.lease_read(output).map_err(io_error)?,
            },
            TYPE_FLUSH => Work::Flush,
            TYPE_GET_ID => {
                let mut id = self.id.as_slice();
                for &(addr, len) in input {
                    let (part, rest) = id.split_at(len.min(id.len()));
                    view.write(addr, part).map_err(io_error)?;
                    id = rest;
                }
                return Ok(None);
            }
            _ => return Err(Status::Unsupported),
        };
        Ok(Some(work))
    }

    /// Returns where in the file a request for `data` at `sector` starts.
    fn offset(&self, sector: u64, data: &[(Gpa, usize)]) -> Result<u64, Status> {
        byte_offset(sector, total_len(data) as u64, self.sectors).ok_or(Status::IoError)
    }

    /// Does the I/O of a request.
    fn perform(&mut self, work: Work) -> io::Result<()> {
        match work {
            Work::Read { offset, memory } => {
                file_io::read_file(&self.file, offset, memory)?;
            }
            Work::Write { offset, memory } => {
                self.unflushed = true;
                file_io::write_file(&self.file, offset, &memory)?;
            }
            Work::Flush => self.flush()?,
        }
        Ok(())
    }
}

/// The driver broke the rules of the queue. The device stops until it is reset.
#[derive(Debug, thiserror::Error)]
pub enum DeviceError {
    #[error("the driver does not use the request queue")]
    NoQueue,
    #[error("virtqueue: {0}")]
    Queue(#[from] virtio_queue::Error),
    #[error("the areas of the virtqueue are not in guest memory")]
    QueueOutsideMemory,
    #[error("malformed descriptor chain {head}")]
    Chain { head: u16 },
    #[error("status byte: {0}")]
    Status(#[source] AccessError),
}

/// What [`BlockCore::serve_next`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    /// There may be more requests.
    Served,
    /// There are none, and the driver sends a notification with the next one.
    Idle,
}

/// Everything it takes to serve a disk, and so the permission to access guest memory for it.
#[derive(Debug)]
pub struct BlockCore {
    backend: BlockBackend,
    queue: Queue,
    /// `None` if the driver polls.
    interrupt: Option<EventFd>,
    memory: Arc<ViewCell>,
}

/// I/O to do for a request while the thread is not an online QSBR reader.
enum Work {
    Read {
        offset: u64,
        memory: GuestWriteLease,
    },
    Write {
        offset: u64,
        memory: GuestReadLease,
    },
    Flush,
}

/// A request taken from the queue.
struct Request {
    head: u16,
    /// Bytes the device may write before the status byte.
    data_len: usize,
    status_addr: Gpa,
    /// The I/O to do, if any, unless the request has failed already.
    work: Result<Option<Work>, Status>,
}

impl BlockCore {
    /// Combines `backend` with what the driver set up. `interrupt` is what to signal after using
    /// buffers. Gives `backend` back if the driver set up no queue.
    pub fn new(
        backend: BlockBackend,
        activation: &Activation,
        interrupt: Option<EventFd>,
        memory: Arc<ViewCell>,
    ) -> Result<Self, (BlockBackend, DeviceError)> {
        let Some(setup) = activation.queues.first().copied().flatten() else {
            return Err((backend, DeviceError::NoQueue));
        };
        let event_idx = activation.features & FEATURE_EVENT_IDX != 0;
        match setup.config.to_queue(event_idx) {
            Ok(queue) => Ok(Self {
                backend,
                queue,
                interrupt,
                memory,
            }),
            Err(error) => Err((backend, error.into())),
        }
    }

    /// Gives up serving the disk.
    pub fn into_backend(self) -> BlockBackend {
        self.backend
    }

    /// Serves the next request, if there is one. Blocks for as long as its I/O takes, during which
    /// `reader` is offline.
    ///
    /// After an error the device must not be used again until the driver resets it.
    pub fn serve_next(
        &mut self,
        reader: QsbrReader,
    ) -> (QsbrReader, Result<Progress, DeviceError>) {
        let mut online = reader.online();
        let taken = take(&mut self.queue, &self.backend, &online.view(&self.memory));
        let reader = online.offline();
        let request = match taken {
            Ok(Ok(request)) => request,
            Ok(Err(progress)) => return (reader, Ok(progress)),
            Err(error) => return (reader, Err(error)),
        };

        let status = match request.work {
            Ok(None) => Status::Ok,
            Ok(Some(work)) => match self.backend.perform(work) {
                Ok(()) => Status::Ok,
                Err(_) => Status::IoError,
            },
            Err(status) => status,
        };
        // The status comes last, so nothing counts as written if the data before it is not.
        let written = match status {
            Status::Ok => request.data_len + 1,
            Status::IoError | Status::Unsupported if request.data_len == 0 => 1,
            Status::IoError | Status::Unsupported => 0,
        };

        let mut online = reader.online();
        let completed = complete(
            &mut self.queue,
            self.interrupt.as_ref(),
            &online.view(&self.memory),
            request.head,
            request.status_addr,
            status,
            written as u32,
        );
        (online.offline(), completed.map(|()| Progress::Served))
    }
}

/// Takes a request from the queue, or finds out what else there is to do.
fn take(
    queue: &mut Queue,
    backend: &BlockBackend,
    view: &ViewGuard<'_>,
) -> Result<Result<Request, Progress>, DeviceError> {
    let memory = view.short_view();
    if !queue.is_valid(&memory) {
        return Err(DeviceError::QueueOutsideMemory);
    }
    let Some(chain) = queue.iter(&memory)?.next() else {
        let more = queue.enable_notification(&memory)?;
        return Ok(Err(if more {
            Progress::Served
        } else {
            Progress::Idle
        }));
    };
    let head = chain.head_index();
    let buffers = Buffers::collect(chain).ok_or(DeviceError::Chain { head })?;
    backend
        .parse(view, head, buffers)
        .map(Ok)
        .ok_or(DeviceError::Chain { head })
}

/// Tells the driver about the outcome of a request.
fn complete(
    queue: &mut Queue,
    interrupt: Option<&EventFd>,
    view: &ViewGuard<'_>,
    head: u16,
    status_addr: Gpa,
    status: Status,
    written: u32,
) -> Result<(), DeviceError> {
    view.write(status_addr, &[status as u8])
        .map_err(DeviceError::Status)?;
    let memory = view.short_view();
    queue.add_used(&memory, head, written)?;
    if queue.needs_notification(&memory)?
        && let Some(interrupt) = interrupt
    {
        // Fails only if 2^64 interrupts are pending, and then this one makes no difference.
        let _ = interrupt.write(1);
    }
    Ok(())
}

/// Returns the byte at which `len` bytes at `sector` start, if they are whole sectors of a disk
/// with `sectors` of them.
const fn byte_offset(sector: u64, len: u64, sectors: u64) -> Option<u64> {
    if !len.is_multiple_of(SECTOR_SIZE) {
        return None;
    }
    match sector.checked_add(len / SECTOR_SIZE) {
        Some(end) if end <= sectors => sector.checked_mul(SECTOR_SIZE),
        _ => None,
    }
}

/// The non-empty buffers of a descriptor chain, by who may write to them.
struct Buffers {
    readable: Vec<(Gpa, usize)>,
    writable: Vec<(Gpa, usize)>,
}

impl Buffers {
    /// Returns `None` if the chain is broken. It ends early where a descriptor does not exist or
    /// where it runs in a circle, which shows in a last descriptor that is not the last.
    fn collect(chain: impl Iterator<Item = Descriptor>) -> Option<Self> {
        let mut buffers = Self {
            readable: Vec::new(),
            writable: Vec::new(),
        };
        let mut complete = false;
        for descriptor in chain {
            complete = !descriptor.has_next();
            let writable = descriptor.is_write_only();
            if !writable && !buffers.writable.is_empty() {
                return None;
            }
            let side = if writable {
                &mut buffers.writable
            } else {
                &mut buffers.readable
            };
            if descriptor.len() > 0 {
                side.push((descriptor.addr().0.into(), descriptor.len() as usize));
            }
        }
        complete.then_some(buffers)
    }
}

fn total_len(buffers: &[(Gpa, usize)]) -> usize {
    buffers.iter().map(|(_, len)| len).sum()
}

/// Splits `buffers` after `at` bytes. Returns `None` if they are shorter, or leave the address
/// space.
#[expect(clippy::type_complexity, reason = "two lists of buffers")]
fn split_at(
    buffers: Vec<(Gpa, usize)>,
    at: usize,
) -> Option<(Vec<(Gpa, usize)>, Vec<(Gpa, usize)>)> {
    let (mut before, mut after) = (Vec::new(), Vec::new());
    let mut left = at;
    for (addr, len) in buffers {
        let taken = left.min(len);
        left -= taken;
        if taken > 0 {
            before.push((addr, taken));
        }
        if taken < len {
            after.push((addr.checked_add(taken as u64)?, len - taken));
        }
    }
    (left == 0).then_some((before, after))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::{fs, process};

    use vmm_sys_util::eventfd::EFD_NONBLOCK;

    use super::*;
    use crate::queue::QueueConfig;
    use crate::testing::GuestRam;
    use crate::transport::QueueSetup;

    const DESCRIPTORS: u64 = 0x1000;
    const AVAILABLE: u64 = 0x2000;
    const USED: u64 = 0x3000;
    const HEADER: u64 = 0x4000;
    const STATUS: u64 = 0x4100;
    const DATA: u64 = 0x5000;

    const NEXT: u16 = 1;
    const WRITE: u16 = 2;

    /// A disk of 8 sectors, each filled with its number, and the driver's side of its queue.
    struct Fixture {
        ram: GuestRam,
        core: BlockCore,
        interrupt: EventFd,
        path: PathBuf,
        requests: u16,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.path);
        }
    }

    impl Fixture {
        fn new(test: &str, read_only: bool) -> Self {
            let path = std::env::temp_dir().join(format!("dbe-block-{}-{test}", process::id()));
            let content: Vec<u8> = (0..8).flat_map(|sector| [sector; 512]).collect();
            fs::write(&path, content).unwrap();
            let backend = BlockBackend::open(&path, read_only, "disk-0").unwrap();

            let ram = GuestRam::new();
            let interrupt = EventFd::new(EFD_NONBLOCK).unwrap();
            let config = QueueConfig::new(
                16,
                QUEUE_SIZE,
                DESCRIPTORS.into(),
                AVAILABLE.into(),
                USED.into(),
            );
            let activation = Activation {
                features: 0,
                queues: vec![Some(QueueSetup {
                    config: config.unwrap(),
                    vector: Some(0),
                })],
                config_vector: None,
            };
            let core = BlockCore::new(
                backend,
                &activation,
                Some(interrupt.try_clone().unwrap()),
                Arc::clone(&ram.cell),
            );
            Self {
                core: core.map_err(|(_, error)| error).unwrap(),
                ram,
                interrupt,
                path,
                requests: 0,
            }
        }

        fn write(&self, addr: u64, data: &[u8]) {
            let mut reader = self.ram.domain.register().unwrap().online();
            reader
                .view(&self.ram.cell)
                .write(addr.into(), data)
                .unwrap();
        }

        fn read<const N: usize>(&self, addr: u64) -> [u8; N] {
            let mut data = [0; N];
            let mut reader = self.ram.domain.register().unwrap().online();
            reader
                .view(&self.ram.cell)
                .read(addr.into(), &mut data)
                .unwrap();
            data
        }

        /// Makes a chain of `(addr, len, flags, next)` available, starting with the first.
        fn submit(&mut self, descriptors: &[(u64, u32, u16, u16)]) {
            for (index, &(addr, len, flags, next)) in descriptors.iter().enumerate() {
                let mut descriptor = [0; 16];
                descriptor[0..8].copy_from_slice(&addr.to_le_bytes());
                descriptor[8..12].copy_from_slice(&len.to_le_bytes());
                descriptor[12..14].copy_from_slice(&flags.to_le_bytes());
                descriptor[14..16].copy_from_slice(&next.to_le_bytes());
                self.write(DESCRIPTORS + 16 * index as u64, &descriptor);
            }
            self.requests += 1;
            self.write(AVAILABLE + 2, &self.requests.to_le_bytes());
        }

        fn serve(&mut self) -> Result<Progress, DeviceError> {
            let reader = self.ram.domain.register().unwrap();
            self.core.serve_next(reader).1
        }

        /// Submits a well-formed request and returns its status and the length the device wrote.
        fn request(&mut self, kind: u32, sector: u64, data: Option<(u32, u16)>) -> (u8, u32) {
            let mut header = [0; 16];
            header[0..4].copy_from_slice(&kind.to_le_bytes());
            header[8..16].copy_from_slice(&sector.to_le_bytes());
            self.write(HEADER, &header);
            self.write(STATUS, &[0xaa]);
            match data {
                Some((len, flags)) => self.submit(&[
                    (HEADER, 16, NEXT, 1),
                    (DATA, len, NEXT | flags, 2),
                    (STATUS, 1, WRITE, 0),
                ]),
                None => self.submit(&[(HEADER, 16, NEXT, 1), (STATUS, 1, WRITE, 0)]),
            }
            assert_eq!(self.serve().unwrap(), Progress::Served);
            assert_eq!(self.interrupt.read().unwrap(), 1);
            let used = USED + 4 + 8 * u64::from((self.requests - 1) % 16);
            let [status] = self.read(STATUS);
            (status, u32::from_le_bytes(self.read(used + 4)))
        }
    }

    #[test]
    fn reads_and_writes_reach_the_file() {
        let mut disk = Fixture::new("read-write", false);
        assert_eq!(disk.serve().unwrap(), Progress::Idle);
        assert_eq!(disk.request(TYPE_IN, 3, Some((1024, WRITE))), (0, 1025));
        assert_eq!(disk.read(DATA), [3; 512]);
        assert_eq!(disk.read(DATA + 512), [4; 512]);

        disk.write(DATA, &[0x77; 512]);
        assert_eq!(disk.request(TYPE_OUT, 7, Some((512, 0))), (0, 1));
        assert_eq!(disk.request(TYPE_FLUSH, 0, None), (0, 1));
        let content = fs::read(&disk.path).unwrap();
        assert_eq!(content[7 * 512..], [0x77; 512]);
        assert_eq!(content[6 * 512..7 * 512], [6; 512]);
        assert_eq!(disk.serve().unwrap(), Progress::Idle);
    }

    #[test]
    fn requests_that_make_no_sense_fail_alone() {
        let mut disk = Fixture::new("errors", false);
        // Past the end, partly past the end, overflowing, and not whole sectors.
        for (sector, len) in [(8, 512), (7, 1024), (u64::MAX, 512), (0, 100)] {
            let (status, _) = disk.request(TYPE_IN, sector, Some((len, WRITE)));
            assert_eq!(status, Status::IoError as u8);
        }
        assert_eq!(disk.request(99, 0, None).0, Status::Unsupported as u8);
        assert_eq!(disk.request(TYPE_IN, 0, Some((512, WRITE))).0, 0);

        // Data that is not in guest memory.
        disk.submit(&[
            (HEADER, 16, NEXT, 1),
            (1 << 40, 512, NEXT | WRITE, 2),
            (STATUS, 1, WRITE, 0),
        ]);
        assert_eq!(disk.serve().unwrap(), Progress::Served);
        assert_eq!(disk.read(STATUS), [Status::IoError as u8]);
    }

    #[test]
    fn a_read_only_disk_refuses_writes() {
        let mut disk = Fixture::new("read-only", true);
        assert_ne!(
            disk.core.backend.description().features & FEATURE_READ_ONLY,
            0
        );
        let (status, _) = disk.request(TYPE_OUT, 0, Some((512, 0)));
        assert_eq!(status, Status::IoError as u8);
        assert_eq!(fs::read(&disk.path).unwrap()[..512], [0; 512]);
    }

    #[test]
    fn the_guest_can_read_the_id() {
        let mut disk = Fixture::new("id", false);
        assert_eq!(disk.request(TYPE_GET_ID, 0, Some((20, WRITE))), (0, 21));
        assert_eq!(disk.read(DATA), *b"disk-0\0\0\0\0\0\0\0\0\0\0\0\0\0\0");
    }

    #[test]
    fn broken_chains_stop_the_device() {
        let chains: [&[(u64, u32, u16, u16)]; 6] = [
            // In a circle.
            &[(HEADER, 16, NEXT, 0)],
            // To a descriptor that does not exist.
            &[(HEADER, 16, NEXT, 16)],
            // Without a status.
            &[(HEADER, 16, 0, 0)],
            // Without a complete header.
            &[(HEADER, 15, NEXT, 1), (STATUS, 1, WRITE, 0)],
            // With nothing but empty buffers.
            &[(HEADER, 0, NEXT, 1), (STATUS, 0, WRITE, 0)],
            // With a header after the status.
            &[(STATUS, 1, NEXT | WRITE, 1), (HEADER, 16, 0, 0)],
        ];
        for chain in chains {
            let mut disk = Fixture::new("chains", false);
            disk.submit(chain);
            let result = disk.serve();
            assert!(
                matches!(result, Err(DeviceError::Chain { head: 0 })),
                "{chain:?}: {result:?}"
            );
        }

        // More requests than the queue has room for.
        let mut disk = Fixture::new("chains", false);
        disk.write(AVAILABLE + 2, &100_u16.to_le_bytes());
        assert!(matches!(disk.serve(), Err(DeviceError::Queue(_))));
    }

    #[test]
    fn buffers_may_be_split_anywhere() {
        let mut disk = Fixture::new("split", false);
        let mut header = [0; 16];
        header[8] = 5;
        disk.write(HEADER, &header);
        disk.submit(&[
            (HEADER, 10, NEXT, 1),
            (HEADER + 10, 6, NEXT, 2),
            (DATA, 100, NEXT | WRITE, 3),
            // The rest of the sector, and the status right after it.
            (DATA + 0x800, 413, WRITE, 0),
        ]);
        assert_eq!(disk.serve().unwrap(), Progress::Served);
        assert_eq!(disk.read(DATA), [5; 100]);
        assert_eq!(disk.read(DATA + 0x800), [5; 412]);
        assert_eq!(disk.read(DATA + 0x800 + 412), [0]);
    }

    #[test]
    fn only_files_and_disks_can_be_opened() {
        let error = BlockBackend::open(Path::new("/dev/null"), false, "").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }
}

#[cfg(kani)]
mod proofs {
    use super::{SECTOR_SIZE, byte_offset};

    #[kani::proof]
    fn requests_stay_on_the_disk() {
        let (sector, len, bytes): (u64, u64, u64) = kani::any();
        // The size of a file, rounded down.
        let sectors = bytes / SECTOR_SIZE;
        if let Some(offset) = byte_offset(sector, len, sectors) {
            assert!(offset <= bytes);
            assert!(len <= bytes - offset);
        }
    }
}
