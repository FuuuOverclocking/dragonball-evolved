//! Modern virtio PCI transport. BAR0 contains four independently described regions.

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use vm_memory::GuestMemoryMmap;

use super::block::Block;
use super::console::Console;
use super::queue::QueueRecord;
use super::{Allocation, IrqLines};

pub const BAR_SIZE: u64 = 0x4000;
pub const NOTIFY: u64 = 0x1000;
pub const ISR: u64 = 0x2000;
pub const DEVICE_CONFIG: u64 = 0x3000;
pub const VERSION_1: u64 = 1 << 32;
pub const ACKNOWLEDGE: u8 = 1;
pub const DRIVER: u8 = 2;
pub const DRIVER_OK: u8 = 4;
pub const FEATURES_OK: u8 = 8;
pub const NEEDS_RESET: u8 = 64;
pub const FAILED: u8 = 128;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PciRecord {
    pub command: u16,
    pub bar: u64,
    pub bar_probe: bool,
    pub device_feature_select: u32,
    pub driver_feature_select: u32,
    pub driver_features: u64,
    pub status: u8,
    pub generation: u8,
    pub queue_select: u16,
    pub queues: Vec<QueueRecord>,
    pub isr: u8,
}

impl PciRecord {
    pub fn new(bar: u64, queues: usize) -> Self {
        Self {
            command: 0,
            bar,
            bar_probe: false,
            device_feature_select: 0,
            driver_feature_select: 0,
            driver_features: 0,
            status: 0,
            generation: 0,
            queue_select: 0,
            queues: vec![QueueRecord::default(); queues],
            isr: 0,
        }
    }

    pub fn validate(&self, queues: usize, features: u64, memory: &GuestMemoryMmap) -> Result<()> {
        ensure!(self.queues.len() == queues, "wrong queue count in snapshot");
        ensure!(
            self.command & !0x406 == 0 && self.isr & !3 == 0,
            "invalid PCI state"
        );
        ensure!(self.status & !0xcf == 0, "unknown virtio status bits");
        if self.status & FEATURES_OK != 0 {
            ensure!(
                self.driver_features & !features == 0 && self.driver_features & VERSION_1 != 0,
                "invalid negotiated features"
            );
            ensure!(
                self.status & (ACKNOWLEDGE | DRIVER) == ACKNOWLEDGE | DRIVER,
                "FEATURES_OK without driver"
            );
        }
        if self.status & DRIVER_OK != 0 {
            ensure!(
                self.status & FEATURES_OK != 0,
                "DRIVER_OK without FEATURES_OK"
            );
        }
        for queue in &self.queues {
            queue.validate(memory)?;
        }
        Ok(())
    }
}

/// Pure negotiation: status is monotone until a full device reset (write zero).
pub fn next_status(old: u8, requested: u8, negotiated: u64, offered: u64) -> u8 {
    if requested == 0 {
        return 0;
    }
    let mut next = requested & 0xcf;
    if next & old != old {
        return old;
    }
    if next & DRIVER != 0 && next & ACKNOWLEDGE == 0 {
        return old;
    }
    if next & FEATURES_OK != 0
        && (next & (ACKNOWLEDGE | DRIVER) != ACKNOWLEDGE | DRIVER
            || negotiated & VERSION_1 == 0
            || negotiated & !offered != 0)
    {
        next &= !FEATURES_OK;
    }
    if next & DRIVER_OK != 0 && next & FEATURES_OK == 0 {
        next &= !DRIVER_OK;
    }
    // NEEDS_RESET is owned by the device, not set by a guest write.
    (next & !NEEDS_RESET) | (old & NEEDS_RESET)
}

pub(super) enum Backend {
    Block(Block),
    Console(Console),
}

pub(super) struct PciDevice {
    pub allocation: Allocation,
    pub state: PciRecord,
    pub backend: Backend,
    pub fault: Option<String>,
}

impl PciDevice {
    pub fn features(&self) -> u64 {
        VERSION_1
            | match &self.backend {
                Backend::Block(b) => b.features(),
                Backend::Console(_) => 0,
            }
    }

    pub fn queue_count(&self) -> usize {
        match self.backend {
            Backend::Block(_) => 1,
            Backend::Console(_) => 2,
        }
    }

    pub fn config_read(&self, offset: usize, data: &mut [u8]) {
        let mut config = [0u8; 256];
        config[0..2].copy_from_slice(&0x1af4u16.to_le_bytes());
        let id: u16 = match self.backend {
            Backend::Block(_) => 0x1042,
            Backend::Console(_) => 0x1043,
        };
        config[2..4].copy_from_slice(&id.to_le_bytes());
        config[4..6].copy_from_slice(&self.state.command.to_le_bytes());
        let status: u16 = 0x10 | if self.state.isr != 0 { 8 } else { 0 };
        config[6..8].copy_from_slice(&status.to_le_bytes());
        config[8] = 1;
        match self.backend {
            Backend::Block(_) => {
                config[10] = 0;
                config[11] = 1;
            }
            Backend::Console(_) => {
                config[10] = 0x80;
                config[11] = 7;
            }
        }
        config[14] = 0;
        let bar = if self.state.bar_probe {
            !(BAR_SIZE as u32 - 1)
        } else {
            self.state.bar as u32
        };
        config[16..20].copy_from_slice(&bar.to_le_bytes());
        config[44..46].copy_from_slice(&0x1af4u16.to_le_bytes());
        config[46..48].copy_from_slice(
            &match self.backend {
                Backend::Block(_) => 2u16,
                Backend::Console(_) => 3u16,
            }
            .to_le_bytes(),
        );
        config[52] = 0x40;
        config[60] = self.allocation.gsi.0 as u8;
        config[61] = 1;
        capability(&mut config, 0x40, 0x50, 16, 1, 0, 56);
        capability(&mut config, 0x50, 0x64, 20, 2, NOTIFY as u32, 0x1000);
        config[0x60..0x64].copy_from_slice(&4u32.to_le_bytes());
        capability(&mut config, 0x64, 0x74, 16, 3, ISR as u32, 1);
        capability(&mut config, 0x74, 0, 16, 4, DEVICE_CONFIG as u32, 64);
        data.fill(0);
        if offset < config.len() {
            let n = data.len().min(config.len() - offset);
            data[..n].copy_from_slice(&config[offset..offset + n]);
        }
    }

    /// The bus validates relocation against all other BARs before calling this.
    pub fn config_write(&mut self, offset: usize, data: &[u8], allow_bar: bool) {
        if (4..6).contains(&offset) && offset + data.len() <= 8 {
            let mut bytes = self.state.command.to_le_bytes();
            let n = data.len().min(6 - offset);
            bytes[offset - 4..offset - 4 + n].copy_from_slice(&data[..n]);
            self.state.command = u16::from_le_bytes(bytes) & 0x406;
        }
        if let Some(bar) = self.proposed_bar(offset, data) {
            if bar == u32::MAX {
                self.state.bar_probe = true;
            } else if allow_bar {
                self.state.bar_probe = false;
                self.state.bar = u64::from(bar & !(BAR_SIZE as u32 - 1));
            }
        }
    }

    pub fn proposed_bar(&self, offset: usize, data: &[u8]) -> Option<u32> {
        if offset < 16 || offset + data.len() > 20 {
            return None;
        }
        let mut bytes = (self.state.bar as u32).to_le_bytes();
        bytes[offset - 16..offset - 16 + data.len()].copy_from_slice(data);
        Some(u32::from_le_bytes(bytes))
    }

    pub fn mmio_read(&mut self, offset: u64, data: &mut [u8]) {
        data.fill(0);
        if offset < 56 && offset + data.len() as u64 <= 56 {
            let common = self.common();
            data.copy_from_slice(&common[offset as usize..offset as usize + data.len()]);
        } else if offset == ISR && data.len() == 1 {
            data[0] = self.state.isr;
            self.state.isr = 0;
        } else if offset >= DEVICE_CONFIG {
            let config = match &self.backend {
                Backend::Block(b) => b.config(),
                Backend::Console(c) => c.config(),
            };
            let start = (offset - DEVICE_CONFIG) as usize;
            if start < config.len() {
                let n = data.len().min(config.len() - start);
                data[..n].copy_from_slice(&config[start..start + n]);
            }
        }
    }

    fn common(&self) -> [u8; 56] {
        let mut data = [0; 56];
        data[0..4].copy_from_slice(&self.state.device_feature_select.to_le_bytes());
        let offered = if self.state.device_feature_select < 2 {
            (self.features() >> (32 * self.state.device_feature_select)) as u32
        } else {
            0
        };
        data[4..8].copy_from_slice(&offered.to_le_bytes());
        data[8..12].copy_from_slice(&self.state.driver_feature_select.to_le_bytes());
        let negotiated = if self.state.driver_feature_select < 2 {
            (self.state.driver_features >> (32 * self.state.driver_feature_select)) as u32
        } else {
            0
        };
        data[12..16].copy_from_slice(&negotiated.to_le_bytes());
        data[16..18].copy_from_slice(&0xffffu16.to_le_bytes());
        data[18..20].copy_from_slice(&(self.queue_count() as u16).to_le_bytes());
        data[20] = self.state.status;
        data[21] = self.state.generation;
        data[22..24].copy_from_slice(&self.state.queue_select.to_le_bytes());
        data[26..28].copy_from_slice(&0xffffu16.to_le_bytes());
        if let Some(q) = self.state.queues.get(usize::from(self.state.queue_select)) {
            data[24..26].copy_from_slice(&q.size.to_le_bytes());
            data[28..30].copy_from_slice(&u16::from(q.enabled).to_le_bytes());
            data[30..32].copy_from_slice(&self.state.queue_select.to_le_bytes());
            data[32..40].copy_from_slice(&q.desc.to_le_bytes());
            data[40..48].copy_from_slice(&q.avail.to_le_bytes());
            data[48..56].copy_from_slice(&q.used.to_le_bytes());
        }
        data
    }

    pub fn mmio_write(&mut self, offset: u64, data: &[u8], memory: &GuestMemoryMmap) -> bool {
        // Notify data is a queue number; its MMIO location must belong to that queue.
        if (NOTIFY..ISR).contains(&offset) {
            if data.len() == 2 {
                let index = u16::from_le_bytes(data.try_into().unwrap());
                return usize::from(index) < self.queue_count()
                    && offset == NOTIFY + u64::from(index) * 4;
            }
            return false;
        }
        if offset >= 56 {
            return false;
        }
        let value = match data.len() {
            1 => u64::from(data[0]),
            2 => u64::from(u16::from_le_bytes(data.try_into().unwrap())),
            4 => u64::from(u32::from_le_bytes(data.try_into().unwrap())),
            8 => u64::from_le_bytes(data.try_into().unwrap()),
            _ => return false,
        };
        match (offset, data.len()) {
            (0, 4) => self.state.device_feature_select = value as u32,
            (8, 4) => self.state.driver_feature_select = value as u32,
            (12, 4)
                if self.state.status & (FEATURES_OK | DRIVER_OK) == 0
                    && self.state.driver_feature_select < 2 =>
            {
                let shift = self.state.driver_feature_select * 32;
                self.state.driver_features =
                    (self.state.driver_features & !(0xffff_ffff << shift)) | (value << shift);
            }
            (20, 1) => {
                let status = next_status(
                    self.state.status,
                    value as u8,
                    self.state.driver_features,
                    self.features(),
                );
                if status == 0 {
                    // Reset virtio state, not PCI command/BAR or already accepted terminal bytes.
                    let mut fresh = PciRecord::new(self.state.bar, self.queue_count());
                    fresh.command = self.state.command;
                    fresh.bar_probe = self.state.bar_probe;
                    fresh.generation = self.state.generation.wrapping_add(1);
                    self.state = fresh;
                    self.fault = None;
                } else {
                    self.state.status = status;
                }
            }
            (22, 2) => self.state.queue_select = value as u16,
            _ => {
                let Some(queue) = self
                    .state
                    .queues
                    .get_mut(usize::from(self.state.queue_select))
                else {
                    return false;
                };
                if queue.enabled || self.state.status & (DRIVER_OK | FAILED | NEEDS_RESET) != 0 {
                    return false;
                }
                match (offset, data.len()) {
                    (24, 2) if value != 0 && value <= 256 && value.is_power_of_two() => {
                        queue.size = value as u16
                    }
                    (28, 2) if value == 1 && self.state.status & FEATURES_OK != 0 => {
                        queue.enabled = true;
                        if let Err(e) = queue.validate(memory) {
                            queue.enabled = false;
                            self.fail(e);
                        }
                    }
                    (32, 8) => queue.desc = value,
                    (40, 8) => queue.avail = value,
                    (48, 8) => queue.used = value,
                    (32, 4) => queue.desc = (queue.desc & !0xffff_ffff) | value,
                    (36, 4) => queue.desc = (queue.desc & 0xffff_ffff) | (value << 32),
                    (40, 4) => queue.avail = (queue.avail & !0xffff_ffff) | value,
                    (44, 4) => queue.avail = (queue.avail & 0xffff_ffff) | (value << 32),
                    (48, 4) => queue.used = (queue.used & !0xffff_ffff) | value,
                    (52, 4) => queue.used = (queue.used & 0xffff_ffff) | (value << 32),
                    _ => {}
                }
            }
        }
        false
    }

    pub fn fail(&mut self, error: impl std::fmt::Display) {
        self.state.status |= NEEDS_RESET;
        self.state.isr |= 2;
        self.fault = Some(error.to_string());
    }

    pub fn irq(&self, lines: &IrqLines) -> Result<()> {
        lines.update(
            &self.allocation,
            self.state.isr != 0 && self.state.command & 0x400 == 0,
        )
    }

    pub fn process(&mut self, memory: &GuestMemoryMmap, lines: &IrqLines) {
        if let Backend::Console(console) = &mut self.backend {
            if let Err(e) = console.poll_host() {
                self.fail(e);
            }
        }
        if self.state.status & (DRIVER_OK | FEATURES_OK | FAILED | NEEDS_RESET)
            == DRIVER_OK | FEATURES_OK
            && self.state.command & 6 == 6
        {
            for index in 0..self.queue_count() {
                if !self.state.queues[index].enabled {
                    continue;
                }
                for _ in 0..32 {
                    let result = self.process_one(index, memory);
                    match result {
                        Ok(true) => {}
                        Ok(false) => break,
                        Err(e) => {
                            self.fail(e);
                            break;
                        }
                    }
                }
                if self.state.status & NEEDS_RESET != 0 {
                    break;
                }
            }
        }
        if let Backend::Console(console) = &mut self.backend {
            if let Err(e) = console.poll_host() {
                self.fail(e);
            }
        }
        if let Err(e) = self.irq(lines) {
            self.fault = Some(e.to_string());
        }
    }

    fn process_one(&mut self, index: usize, memory: &GuestMemoryMmap) -> Result<bool> {
        let Some(chain) = self.state.queues[index].peek(memory)? else {
            return Ok(false);
        };
        let used = match &mut self.backend {
            Backend::Block(block) => {
                Some(block.request(memory, &chain, self.state.driver_features)?)
            }
            Backend::Console(console) if index == 0 => console.receive(memory, &chain)?,
            Backend::Console(console) => console.transmit(memory, &chain)?,
        };
        let Some(used) = used else {
            return Ok(false);
        };
        if self.state.queues[index].complete(memory, chain.head, used)? {
            self.state.isr |= 1;
        }
        Ok(true)
    }
}

fn capability(
    config: &mut [u8; 256],
    at: usize,
    next: u8,
    length: u8,
    kind: u8,
    offset: u32,
    size: u32,
) {
    config[at] = 9;
    config[at + 1] = next;
    config[at + 2] = length;
    config[at + 3] = kind;
    config[at + 4] = 0;
    config[at + 8..at + 12].copy_from_slice(&offset.to_le_bytes());
    config[at + 12..at + 16].copy_from_slice(&size.to_le_bytes());
}

pub(super) fn root_config(offset: usize, data: &mut [u8]) {
    let mut config = [0; 256];
    config[0..2].copy_from_slice(&0x8086u16.to_le_bytes());
    config[2..4].copy_from_slice(&0x1237u16.to_le_bytes());
    config[11] = 6;
    data.fill(0);
    if offset < config.len() {
        let n = data.len().min(config.len() - offset);
        data[..n].copy_from_slice(&config[offset..offset + n]);
    }
}
