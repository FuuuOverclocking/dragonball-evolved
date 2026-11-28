//! Bounded split-ring access. Descriptor metadata is copied before any backend I/O.

use std::sync::atomic::{Ordering, fence};

use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use virtio_queue::{Queue, QueueState, QueueT};
use vm_memory::{Bytes, GuestAddress, GuestMemory, GuestMemoryMmap, Permissions};

pub const QUEUE_SIZE: u16 = 256;
pub const MAX_CHAIN_BYTES: usize = 8 << 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueRecord {
    pub size: u16,
    pub enabled: bool,
    pub desc: u64,
    pub avail: u64,
    pub used: u64,
    pub next_avail: u16,
    pub next_used: u16,
}

impl Default for QueueRecord {
    fn default() -> Self {
        Self {
            size: QUEUE_SIZE,
            enabled: false,
            desc: 0,
            avail: 0,
            used: 0,
            next_avail: 0,
            next_used: 0,
        }
    }
}

impl QueueRecord {
    pub fn queue(&self) -> Result<Queue> {
        Ok(Queue::try_from(QueueState {
            max_size: QUEUE_SIZE,
            size: self.size,
            ready: self.enabled,
            desc_table: self.desc,
            avail_ring: self.avail,
            used_ring: self.used,
            next_avail: self.next_avail,
            next_used: self.next_used,
            event_idx_enabled: false,
        })?)
    }

    pub fn validate(&self, memory: &GuestMemoryMmap) -> Result<()> {
        ensure!(
            self.size != 0 && self.size <= QUEUE_SIZE && self.size.is_power_of_two(),
            "invalid queue size"
        );
        if !self.enabled {
            // Incomplete address programming is guest state, not an active DMA capability.
            return Ok(());
        }
        let q = self.queue()?;
        ensure!(q.is_valid(memory), "queue rings outside guest RAM");
        let ranges = [
            (self.desc, u64::from(self.size) * 16),
            (self.avail, u64::from(self.size) * 2 + 6),
            (self.used, u64::from(self.size) * 8 + 6),
        ];
        for (i, &(a, len)) in ranges.iter().enumerate() {
            let end = a
                .checked_add(len)
                .ok_or_else(|| anyhow::anyhow!("ring overflow"))?;
            for &(b, other_len) in &ranges[i + 1..] {
                let other_end = b
                    .checked_add(other_len)
                    .ok_or_else(|| anyhow::anyhow!("ring overflow"))?;
                ensure!(end <= b || other_end <= a, "overlapping queue rings");
            }
        }
        Ok(())
    }

    /// A malicious producer cannot make one dispatch scan an unbounded ring.
    pub(super) fn peek(&self, memory: &GuestMemoryMmap) -> Result<Option<Chain>> {
        self.validate(memory)?;
        ensure!(self.enabled, "disabled queue");
        let q = self.queue()?;
        let avail = q.avail_idx(memory, Ordering::Acquire)?.0;
        let count = avail.wrapping_sub(self.next_avail);
        ensure!(count <= self.size, "available index exceeds queue size");
        if count == 0 {
            return Ok(None);
        }
        let slot = self.next_avail % self.size;
        let mut raw = [0; 2];
        memory.read_slice(&mut raw, GuestAddress(self.avail + 4 + u64::from(slot) * 2))?;
        let head = u16::from_le_bytes(raw);
        ensure!(head < self.size, "invalid descriptor head");
        let mut seen = vec![false; usize::from(self.size)];
        let mut descriptors = Vec::new();
        let mut index = head;
        let mut total = 0usize;
        loop {
            ensure!(
                index < self.size && !seen[usize::from(index)],
                "descriptor cycle or invalid next"
            );
            seen[usize::from(index)] = true;
            let mut raw = [0; 16];
            memory.read_slice(&mut raw, GuestAddress(self.desc + u64::from(index) * 16))?;
            let addr = u64::from_le_bytes(raw[0..8].try_into()?);
            let len = u32::from_le_bytes(raw[8..12].try_into()?) as usize;
            let flags = u16::from_le_bytes(raw[12..14].try_into()?);
            let next = u16::from_le_bytes(raw[14..16].try_into()?);
            // Neither indirect descriptors nor packed rings are advertised.
            ensure!(flags & !3 == 0, "unsupported descriptor flags");
            ensure!(
                addr.checked_add(len as u64).is_some(),
                "descriptor address overflow"
            );
            let write = flags & 2 != 0;
            ensure!(
                len == 0
                    || memory.check_range(
                        GuestAddress(addr),
                        len,
                        if write {
                            Permissions::Write
                        } else {
                            Permissions::Read
                        }
                    ),
                "descriptor outside guest RAM"
            );
            total = total
                .checked_add(len)
                .ok_or_else(|| anyhow::anyhow!("chain length overflow"))?;
            ensure!(
                total <= MAX_CHAIN_BYTES + 4096,
                "descriptor chain too large"
            );
            descriptors.push(Descriptor { addr, len, write });
            if flags & 1 == 0 {
                break;
            }
            index = next;
        }
        Ok(Some(Chain { head, descriptors }))
    }

    /// Publish buffers before used.idx, then observe the driver's suppression flag.
    pub fn complete(&mut self, memory: &GuestMemoryMmap, head: u16, len: u32) -> Result<bool> {
        let mut queue = self.queue()?;
        queue.add_used(memory, head, len)?;
        self.next_used = queue.next_used();
        self.next_avail = self.next_avail.wrapping_add(1);
        fence(Ordering::SeqCst);
        let mut flags = [0; 2];
        memory.read_slice(&mut flags, GuestAddress(self.avail))?;
        Ok(u16::from_le_bytes(flags) & 1 == 0)
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Descriptor {
    pub addr: u64,
    pub len: usize,
    pub write: bool,
}

#[derive(Debug)]
pub(super) struct Chain {
    pub head: u16,
    pub descriptors: Vec<Descriptor>,
}

impl Chain {
    pub fn directional(&self, write: bool) -> Result<usize> {
        let mut total = 0;
        for d in &self.descriptors {
            if d.write != write {
                bail!("incorrect descriptor direction");
            }
            total += d.len;
        }
        ensure!(
            total <= MAX_CHAIN_BYTES,
            "I/O exceeds bounded staging buffer"
        );
        Ok(total)
    }
}
