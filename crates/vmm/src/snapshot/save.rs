use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use api::{ApiError, ApiErrorKind};
use logger::info_unlimited;
use serde::Serialize;

use crate::devices::virtio::DeviceLostError;
use crate::kvm::{KvmError, StateError};
use crate::snapshot::memory_file::{self, CopyError};
use crate::snapshot::{DiskStamp, MEMORY_FILE, MachineState, STATE_FILE, VERSION};
use crate::task::{CancelFlag, Cancelled};

/// The state file until it is complete.
const UNFINISHED_STATE_FILE: &str = "state.json.tmp";

/// Everything to save of a machine, which has to stand still until that is done.
pub(crate) struct Snapshot {
    pub machine: MachineState,
    /// The backing of the RAM.
    pub memory: File,
    /// The disks with their IDs.
    pub disks: Vec<(String, File)>,
}

/// What the state file holds.
#[derive(Serialize)]
struct Document<'a> {
    version: u32,
    disks: BTreeMap<&'a str, DiskStamp>,
    machine: &'a MachineState,
}

/// Why a machine cannot be saved. It can go on nevertheless.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SaveError {
    #[error("the clocks of the VM could not be stopped")]
    ClocksRun,
    #[error("read the state of the VM: {0}")]
    Vm(#[from] KvmError),
    #[error("read the state of a vCPU: {0}")]
    Vcpu(#[from] StateError),
    #[error(transparent)]
    DeviceLost(#[from] DeviceLostError),
    #[error("{0:?} has a snapshot already")]
    AlreadyExists(PathBuf),
    #[error("another VMM is saving to {0:?}")]
    InUse(PathBuf),
    #[error("{action}: {source}")]
    Io {
        action: &'static str,
        source: io::Error,
    },
    #[error("encode the state: {0}")]
    Encode(#[source] serde_json::Error),
    #[error(transparent)]
    Cancelled(#[from] Cancelled),
    #[error("writing the snapshot panicked")]
    Panicked,
}

impl SaveError {
    /// Says what was tried, for an error of the host.
    pub(crate) fn io(action: &'static str) -> impl FnOnce(io::Error) -> Self {
        move |source| Self::Io { action, source }
    }
}

impl From<SaveError> for ApiError {
    fn from(error: SaveError) -> Self {
        let kind = match error {
            SaveError::AlreadyExists(_) => ApiErrorKind::InvalidArgument,
            SaveError::InUse(_) => ApiErrorKind::Busy,
            SaveError::Vcpu(StateError::Nested) => ApiErrorKind::Unsupported,
            SaveError::Cancelled(_) => ApiErrorKind::ShuttingDown,
            SaveError::ClocksRun
            | SaveError::Vm(_)
            | SaveError::Vcpu(_)
            | SaveError::DeviceLost(_)
            | SaveError::Io { .. }
            | SaveError::Encode(_)
            | SaveError::Panicked => ApiErrorKind::Internal,
        };
        Self::new(kind, format_args!("save the VM: {error}"))
    }
}

/// Writes `snapshot` to `dir`, and returns once it cannot get lost anymore.
///
/// If this fails, it leaves no part of the snapshot behind. If the VMM does not live to see the end
/// of it, there may be a memory file, which the next attempt replaces.
pub(crate) fn save(dir: &Path, snapshot: &Snapshot, cancel: &CancelFlag) -> Result<(), SaveError> {
    let created = match DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
        Err(error) => return Err(SaveError::io("create the directory")(error)),
    };
    let handle = File::open(dir).map_err(SaveError::io("open the directory"))?;
    match handle.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Err(SaveError::InUse(dir.into())),
        Err(TryLockError::Error(error)) => return Err(SaveError::io("lock the directory")(error)),
    }
    if fs::exists(dir.join(STATE_FILE)).map_err(SaveError::io("look for a snapshot"))? {
        return Err(SaveError::AlreadyExists(dir.into()));
    }

    let written = write(dir, snapshot, cancel).and_then(|()| {
        handle
            .sync_all()
            .map_err(SaveError::io("sync the directory"))?;
        if created {
            // Since it is new, it is no link that would lead elsewhere.
            File::open(dir.join(".."))
                .and_then(|parent| parent.sync_all())
                .map_err(SaveError::io("sync the parent directory"))?;
        }
        Ok(())
    });
    if written.is_err() {
        // The state file goes first, because it vouches for the other.
        for file in [STATE_FILE, UNFINISHED_STATE_FILE, MEMORY_FILE] {
            let _ = fs::remove_file(dir.join(file));
        }
        if created {
            let _ = fs::remove_dir(dir);
        }
    }
    written
}

fn write(dir: &Path, snapshot: &Snapshot, cancel: &CancelFlag) -> Result<(), SaveError> {
    // The guest has not asked for all of its writes to be durable, but the snapshot takes them for
    // done.
    let mut disks = BTreeMap::new();
    for (id, disk) in &snapshot.disks {
        cancel.check()?;
        disk.sync_data().map_err(SaveError::io("sync a disk"))?;
        let stamp = DiskStamp::of(disk).map_err(SaveError::io("look at a disk"))?;
        disks.insert(id.as_str(), stamp);
    }

    let memory = create(&dir.join(MEMORY_FILE)).map_err(SaveError::io("create the memory file"))?;
    let len = snapshot.memory.metadata().map(|metadata| metadata.len());
    let len = len.map_err(SaveError::io("look at the memory"))?;
    memory
        .set_len(len)
        .map_err(SaveError::io("resize the memory file"))?;
    memory_file::copy_sparse(&snapshot.memory, &memory, len, cancel).map_err(
        |error| match error {
            CopyError::Io(error) => SaveError::io("write the memory file")(error),
            CopyError::Cancelled(cancelled) => cancelled.into(),
        },
    )?;
    memory
        .sync_all()
        .map_err(SaveError::io("sync the memory file"))?;
    cancel.check()?;

    let document = Document {
        version: VERSION,
        disks,
        machine: &snapshot.machine,
    };
    let state = serde_json::to_vec(&document).map_err(SaveError::Encode)?;
    let unfinished = dir.join(UNFINISHED_STATE_FILE);
    write_state(&unfinished, &state).map_err(SaveError::io("write the state file"))?;
    fs::rename(&unfinished, dir.join(STATE_FILE))
        .map_err(SaveError::io("rename the state file"))?;
    info_unlimited!(
        "Saved the VM to {dir:?}: {len} bytes of memory, {} bytes of state",
        state.len()
    );
    Ok(())
}

fn write_state(path: &Path, state: &[u8]) -> io::Result<()> {
    let mut file = create(path)?;
    file.write_all(state)?;
    file.sync_all()
}

/// Creates an empty file at `path`, which only its owner can read: it has what the guest keeps
/// secret.
fn create(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
}
