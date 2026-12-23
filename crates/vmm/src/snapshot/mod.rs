//! Snapshots: a machine that stands still, written down in a directory, and read back.
//!
//! What a machine consists of is up to [`Machine`](crate::machine::Machine) and
//! [`RunningMachine`](crate::machine::RunningMachine). This module knows only how to keep it:
//!
//! - `memory` is the RAM of the guest at the offsets it has in its backing, with holes where the
//!   guest has never written.
//! - `state.json` is everything else, see [`MachineState`]. It is written last and appears all at
//!   once, so a directory that has it has a complete snapshot.
//!
//! Neither function here may run on `vmm-main`, which cannot wait for disks.

mod load;
mod memory_file;
mod save;

use std::fs::File;
use std::io::{self, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;

use kvm_bindings::kvm_cpuid_entry2;
use memory::MemoryMap;
use primitive::VcpuId;
use serde::{Deserialize, Serialize};

pub(crate) use self::load::{LoadError, Loaded, load};
pub(crate) use self::save::{SaveError, Snapshot, save};
use crate::arch::x86_64::cpu;
use crate::devices::DevicesState;
use crate::kvm::{KvmContext, Raw, VcpuState, VmState};
use crate::machine::DeviceSpec;

const STATE_FILE: &str = "state.json";
const MEMORY_FILE: &str = "memory";

/// The format of the state file. There is no compatibility between versions yet, so any change to
/// what is in there needs another one.
const VERSION: u32 = 1;

/// A machine that stands still, except for its memory and what is on its disks.
///
/// Whatever follows from this is not part of it, such as the routes of interrupts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct MachineState {
    /// What KVM offered to guests on the host it ran on.
    pub cpuid: CpuidTable,
    pub spec: DeviceSpec,
    pub memory: MemoryMap,
    pub vm: VmState,
    /// In the order of their IDs, which start from 0.
    pub vcpus: Vec<VcpuState>,
    pub devices: DevicesState,
}

/// The CPU that vCPU 0 finds itself on. Those of the others follow from it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct CpuidTable(Vec<Raw<kvm_cpuid_entry2>>);

impl CpuidTable {
    /// Returns the table of a machine with this many vCPUs on this host.
    pub(crate) fn of_host(ctx: &KvmContext, vcpus: u32) -> Self {
        // What KVM returns depends on which CPU it was asked on, until it is made to fit a vCPU.
        let mut table = ctx.supported_cpuid().clone();
        cpu::patch_cpuid(table.as_mut_slice(), VcpuId::new(0), vcpus);
        Self(table.as_slice().iter().copied().map(Raw).collect())
    }

    /// Returns the first leaf in which the tables differ.
    pub(crate) fn first_difference(&self, other: &Self) -> Option<u32> {
        let mut pairs = self.0.iter().zip(&other.0);
        let differing = pairs.find(|(ours, theirs)| ours != theirs);
        // If one is the start of the other, there is one leaf too many.
        let at = self.0.len().min(other.0.len());
        let extra = self.0.get(at).or(other.0.get(at));
        differing
            .map(|(ours, _)| ours)
            .or(extra)
            .map(|entry| entry.0.function)
    }
}

/// What a disk looks like from outside, to notice that it is not what the guest left.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DiskStamp {
    size: u64,
    /// Seconds and nanoseconds. `None` for a block device, which does not know.
    modified: Option<(i64, i64)>,
}

impl DiskStamp {
    pub(crate) fn of(mut disk: &File) -> io::Result<Self> {
        let metadata = disk.metadata()?;
        if metadata.is_file() {
            return Ok(Self {
                size: metadata.len(),
                modified: Some((metadata.mtime(), metadata.mtime_nsec())),
            });
        }
        Ok(Self {
            size: disk.seek(SeekFrom::End(0))?,
            modified: None,
        })
    }

    /// Forgets when the disk was modified, for a copy of it.
    fn size_only(self) -> Self {
        Self {
            modified: None,
            ..self
        }
    }

    /// Returns whether a disk that looks like `actual` can be the one this was made of.
    pub(crate) fn allows(&self, actual: &Self) -> bool {
        self.size == actual.size && (self.modified.is_none() || self.modified == actual.modified)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_disk_must_be_the_same_and_a_copy_as_large() {
        let stamp = |size, modified| DiskStamp { size, modified };
        let saved = stamp(4096, Some((1, 2)));
        assert!(saved.allows(&saved));
        assert!(!saved.allows(&stamp(4096, Some((1, 3)))));
        assert!(!saved.allows(&stamp(4096, None)));
        assert!(!saved.allows(&stamp(8192, Some((1, 2)))));

        let copy = saved.size_only();
        assert!(copy.allows(&stamp(4096, Some((1, 3)))));
        assert!(copy.allows(&stamp(4096, None)));
        assert!(!copy.allows(&stamp(8192, None)));
    }

    #[test]
    fn the_first_leaf_that_differs_is_found() {
        let entry = |function, eax| {
            Raw(kvm_cpuid_entry2 {
                function,
                eax,
                ..Default::default()
            })
        };
        let table = |entries: &[_]| CpuidTable(entries.to_vec());
        let host = table(&[entry(0, 1), entry(1, 5)]);
        assert_eq!(host.first_difference(&host.clone()), None);
        let changed = table(&[entry(0, 1), entry(1, 6)]);
        assert_eq!(host.first_difference(&changed), Some(1));
        let longer = table(&[entry(0, 1), entry(1, 5), entry(7, 0)]);
        assert_eq!(host.first_difference(&longer), Some(7));
        assert_eq!(longer.first_difference(&host), Some(7));
    }
}
