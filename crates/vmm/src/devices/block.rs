//! Raw-file virtio-blk. No host offset, allocation size, or direction is trusted.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;

use anyhow::{Context, Result, ensure};
use api::disk::DiskConfig;
use serde::{Deserialize, Serialize};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

use super::queue::{Chain, MAX_CHAIN_BYTES};

pub const F_SIZE_MAX: u64 = 1 << 1;
pub const F_SEG_MAX: u64 = 1 << 2;
pub const F_RO: u64 = 1 << 5;
pub const F_FLUSH: u64 = 1 << 9;
pub const SIZE_MAX: usize = 65536;
pub const SEG_MAX: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockRecord {
    pub id: String,
    pub capacity_sectors: u64,
    pub read_only: bool,
}

pub(super) struct Block {
    file: File,
    pub record: BlockRecord,
}

impl Block {
    pub fn open(config: &DiskConfig, saved: Option<&BlockRecord>) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(!config.read_only)
            .open(&config.path)
            .with_context(|| format!("open raw disk {}", config.id))?;
        let metadata = file.metadata()?;
        ensure!(metadata.is_file(), "raw disk must be a regular file");
        ensure!(
            metadata.len() % 512 == 0,
            "raw disk length must be sector aligned"
        );
        let record = BlockRecord {
            id: config.id.clone(),
            capacity_sectors: metadata.len() / 512,
            read_only: config.read_only,
        };
        if let Some(saved) = saved {
            ensure!(
                *saved == record,
                "disk identity, size, or read-only mode changed on restore"
            );
        }
        Ok(Self { file, record })
    }

    pub fn features(&self) -> u64 {
        F_SIZE_MAX | F_SEG_MAX | F_FLUSH | if self.record.read_only { F_RO } else { 0 }
    }

    pub fn config(&self) -> Vec<u8> {
        let mut data = vec![0; 64];
        data[0..8].copy_from_slice(&self.record.capacity_sectors.to_le_bytes());
        data[8..12].copy_from_slice(&(SIZE_MAX as u32).to_le_bytes());
        data[12..16].copy_from_slice(&(SEG_MAX as u32).to_le_bytes());
        data[20..24].copy_from_slice(&512u32.to_le_bytes());
        data
    }

    /// Duplicate the opened backing inode rather than resolving its path again.
    pub(crate) fn snapshot_file(&self) -> Result<File> {
        Ok(self.file.try_clone()?)
    }

    /// Blocking backend I/O. Lifecycle callers must run this on an outer task,
    /// never the main event loop; a stop request cannot cancel sync_data.
    pub fn flush(&self) -> Result<()> {
        if !self.record.read_only {
            self.file.sync_data()?;
        }
        Ok(())
    }

    /// Structural errors require device reset; valid requests report backend errors in status.
    pub fn request(
        &mut self,
        memory: &GuestMemoryMmap,
        chain: &Chain,
        features: u64,
    ) -> Result<u32> {
        ensure!(
            chain.descriptors.len() >= 2,
            "block request lacks header/status"
        );
        let header = chain.descriptors[0];
        let status = *chain.descriptors.last().unwrap();
        ensure!(!header.write && header.len >= 16, "invalid block header");
        ensure!(
            status.write && status.len >= 1,
            "invalid block status descriptor"
        );
        let data = &chain.descriptors[1..chain.descriptors.len() - 1];
        ensure!(data.len() <= SEG_MAX, "too many block segments");
        let mut raw = [0; 16];
        memory.read_slice(&mut raw, GuestAddress(header.addr))?;
        let kind = u32::from_le_bytes(raw[0..4].try_into()?);
        let sector = u64::from_le_bytes(raw[8..16].try_into()?);
        let mut total = 0usize;
        for d in data {
            ensure!(d.len <= SIZE_MAX, "block segment too large");
            total = total
                .checked_add(d.len)
                .ok_or_else(|| anyhow::anyhow!("block length overflow"))?;
        }
        ensure!(total <= MAX_CHAIN_BYTES, "block request too large");
        let direction = match kind {
            0 | 8 => Some(true),
            1 => Some(false),
            _ => None,
        };
        if let Some(write) = direction {
            ensure!(
                data.iter().all(|d| d.write == write),
                "incorrect block data direction"
            );
        }
        let mut used = 1;
        let result = match kind {
            0 | 1 => {
                // All validation precedes reads/writes to the backend. Overflow cannot wrap into
                // a different sector, and guest OUT cannot extend the host file.
                let offset = sector.checked_mul(512);
                let end = offset.and_then(|o| o.checked_add(total as u64));
                let capacity = self.record.capacity_sectors.checked_mul(512);
                if !total.is_multiple_of(512)
                    || end.is_none()
                    || capacity.is_none()
                    || end > capacity
                    || (kind == 1 && self.record.read_only)
                {
                    1
                } else {
                    let mut buffer = vec![0; total];
                    let offset = offset.unwrap();
                    if kind == 0 {
                        if self.file.read_exact_at(&mut buffer, offset).is_err() {
                            1
                        } else {
                            let mut cursor = 0;
                            for d in data {
                                memory.write_slice(
                                    &buffer[cursor..cursor + d.len],
                                    GuestAddress(d.addr),
                                )?;
                                cursor += d.len;
                            }
                            used += total as u32;
                            0
                        }
                    } else {
                        let mut cursor = 0;
                        for d in data {
                            memory.read_slice(
                                &mut buffer[cursor..cursor + d.len],
                                GuestAddress(d.addr),
                            )?;
                            cursor += d.len;
                        }
                        if self.file.write_all_at(&buffer, offset).is_ok() {
                            0
                        } else {
                            1
                        }
                    }
                }
            }
            4 => {
                ensure!(data.is_empty(), "FLUSH contains data descriptors");
                if features & F_FLUSH == 0 {
                    2
                } else if self.flush().is_ok() {
                    0
                } else {
                    1
                }
            }
            8 => {
                if total < 20 {
                    1
                } else {
                    let mut id = [0; 20];
                    let bytes = self.record.id.as_bytes();
                    let n = bytes.len().min(id.len());
                    id[..n].copy_from_slice(&bytes[..n]);
                    let mut cursor = 0;
                    for d in data {
                        let n = d.len.min(20 - cursor);
                        memory.write_slice(&id[cursor..cursor + n], GuestAddress(d.addr))?;
                        cursor += n;
                        if cursor == 20 {
                            break;
                        }
                    }
                    used += 20;
                    0
                }
            }
            _ => 2,
        };
        memory.write_slice(&[result], GuestAddress(status.addr))?;
        Ok(used)
    }
}
