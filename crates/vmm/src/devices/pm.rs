//! Fixed ACPI PM registers. Only the shell owns a host clock; replay retains
//! guest ticks and the fractional tick numerator, never a host timestamp.

use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use super::BusEffect;

pub const TIMER_HZ: u32 = 3_579_545;
const NANOS_PER_SECOND: u128 = 1_000_000_000;
const SCI_EN: u16 = 1;
const PWRBTN_STS: u16 = 1 << 8;
// Only the fixed power button is implemented. Reserved/unimplemented events
// retained in a record must not raise SCI merely because the guest enabled them.
const FIXED_EVENT_MASK: u16 = PWRBTN_STS;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PmRecord {
    pub event_status: u16,
    pub event_enable: u16,
    pub control: u16,
    pub ticks: u32,
    // Fractional ticks, in units of 1 / 1_000_000_000 tick. Preserving this
    // makes advance(a).advance(b) equal advance(a + b), including pause cycles.
    pub tick_remainder: u32,
}

impl Default for PmRecord {
    fn default() -> Self {
        Self {
            event_status: 0,
            event_enable: 0,
            control: SCI_EN,
            ticks: 0,
            tick_remainder: 0,
        }
    }
}

impl PmRecord {
    /// Pure, idempotent event injection; neither guest time nor fractional ticks change.
    #[allow(dead_code)] // Used by the forthcoming runtime power-button entrypoint.
    pub fn press_power_button(&self) -> Self {
        Self {
            event_status: self.event_status | PWRBTN_STS,
            ..self.clone()
        }
    }

    pub fn sci_level(&self) -> bool {
        self.control & SCI_EN != 0 && self.event_status & self.event_enable & FIXED_EVENT_MASK != 0
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(self.control & SCI_EN != 0, "PM SCI_EN must remain set");
        ensure!(
            u128::from(self.tick_remainder) < NANOS_PER_SECOND,
            "invalid PM fractional tick"
        );
        Ok(())
    }

    /// Pure advancement, modulo the advertised 32-bit counter. Duration's
    /// entire range times TIMER_HZ fits u128; splitting time cannot lose ticks.
    pub fn advance(&self, elapsed: Duration) -> Self {
        let numerator = elapsed.as_nanos() * u128::from(TIMER_HZ) + u128::from(self.tick_remainder);
        Self {
            ticks: self
                .ticks
                .wrapping_add((numerator / NANOS_PER_SECOND) as u32),
            tick_remainder: (numerator % NANOS_PER_SECOND) as u32,
            ..self.clone()
        }
    }

    fn read(&self, offset: u16, data: &mut [u8]) {
        data.fill(0xff);
        if !matches!(data.len(), 1 | 2 | 4) {
            return;
        }
        let mut registers = [0xff; 12];
        registers[0..2].copy_from_slice(&self.event_status.to_le_bytes());
        registers[2..4].copy_from_slice(&self.event_enable.to_le_bytes());
        registers[4..6].copy_from_slice(&(self.control | SCI_EN).to_le_bytes());
        registers[8..12].copy_from_slice(&self.ticks.to_le_bytes());
        if register_access(offset, data.len()) {
            let start = usize::from(offset);
            data.copy_from_slice(&registers[start..start + data.len()]);
        }
    }

    fn write(&self, offset: u16, data: &[u8]) -> (Self, Option<BusEffect>) {
        let mut next = self.clone();
        if !matches!(data.len(), 1 | 2 | 4) || !register_access(offset, data.len()) {
            return (next, None);
        }
        if offset < 4 {
            let mut status = self.event_status.to_le_bytes();
            let mut enable = self.event_enable.to_le_bytes();
            for (index, value) in data.iter().enumerate() {
                let register = usize::from(offset) + index;
                if register < 2 {
                    status[register] &= !value; // Event status is write-one-to-clear.
                } else {
                    enable[register - 2] = *value;
                }
            }
            next.event_status = u16::from_le_bytes(status);
            next.event_enable = u16::from_le_bytes(enable);
        } else if offset < 6 {
            let mut control = self.control.to_le_bytes();
            let start = usize::from(offset - 4);
            control[start..start + data.len()].copy_from_slice(data);
            next.control = u16::from_le_bytes(control) | SCI_EN;
            if next.control & (1 << 13) != 0 && (next.control >> 10) & 7 == 5 {
                return (next, Some(BusEffect::PowerOff));
            }
        }
        // The timer is read-only. Power-button status remains pending until W1C.
        (next, None)
    }
}

fn register_access(offset: u16, len: usize) -> bool {
    let end = usize::from(offset) + len;
    (offset < 4 && end <= 4)
        || ((4..6).contains(&offset) && end <= 6)
        || ((8..12).contains(&offset) && end <= 12)
}

enum Clock {
    Running(Instant),
    Paused,
}

pub(super) struct Pm {
    record: PmRecord,
    clock: Clock,
}

impl Pm {
    pub fn new(now: Instant) -> Self {
        Self {
            record: PmRecord::default(),
            clock: Clock::Running(now),
        }
    }

    pub fn restore(record: PmRecord) -> Result<Self> {
        record.validate()?;
        Ok(Self {
            record,
            clock: Clock::Paused,
        })
    }

    pub fn record(&self, now: Instant) -> PmRecord {
        match self.clock {
            Clock::Running(since) => self.record.advance(now.duration_since(since)),
            Clock::Paused => self.record.clone(),
        }
    }

    pub fn paused_record(&self) -> Result<PmRecord> {
        ensure!(
            matches!(self.clock, Clock::Paused),
            "pause PM before recording"
        );
        Ok(self.record.clone())
    }

    pub fn pause(&mut self, now: Instant) {
        self.record = self.record(now);
        self.clock = Clock::Paused;
    }

    pub fn resume(&mut self, now: Instant) {
        if matches!(self.clock, Clock::Paused) {
            self.clock = Clock::Running(now);
        }
    }

    pub fn sci_level(&self) -> bool {
        self.record.sci_level()
    }

    #[allow(dead_code)] // Shell mechanism; runtime supplies Running admission.
    pub fn press_power_button(&mut self, now: Instant) -> bool {
        self.record = self.record(now).press_power_button();
        if matches!(self.clock, Clock::Running(_)) {
            self.clock = Clock::Running(now);
        }
        self.sci_level()
    }

    pub fn read(&self, offset: u16, data: &mut [u8], now: Instant) {
        self.record(now).read(offset, data);
    }

    pub fn write(&mut self, offset: u16, data: &[u8], now: Instant) -> Option<BusEffect> {
        let (record, effect) = self.record(now).write(offset, data);
        self.record = record;
        if matches!(self.clock, Clock::Running(_)) {
            self.clock = Clock::Running(now);
        }
        effect
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frequency_wrap_and_split_advancement_are_exact() {
        let record = PmRecord::default();
        assert_eq!(record.advance(Duration::from_secs(1)).ticks, TIMER_HZ);
        assert_eq!(record.advance(Duration::from_secs(10)).ticks, TIMER_HZ * 10);
        let a = Duration::from_nanos(123_456_789);
        let b = Duration::from_nanos(987_654_321);
        assert_eq!(record.advance(a).advance(b), record.advance(a + b));
        let near_wrap = PmRecord {
            ticks: u32::MAX - TIMER_HZ + 1,
            ..record
        };
        assert_eq!(near_wrap.advance(Duration::from_secs(1)).ticks, 0);
        let micros = PmRecord::default().advance(Duration::from_micros(1));
        assert_eq!(micros.ticks, 3);
        assert_eq!(micros.tick_remainder, 579_545_000);
        let numerator = Duration::MAX.as_nanos() * u128::from(TIMER_HZ);
        let maximum = PmRecord::default().advance(Duration::MAX);
        assert_eq!(maximum.ticks, (numerator / NANOS_PER_SECOND) as u32);
        assert_eq!(
            maximum.tick_remainder,
            (numerator % NANOS_PER_SECOND) as u32
        );
    }

    #[test]
    fn partial_register_access_w1c_and_read_only_sci_timer() {
        let record = PmRecord {
            event_status: 0xabcd,
            ticks: 0x1234_5678,
            ..PmRecord::default()
        };
        let (record, effect) = record.write(1, &[0x0b, 0x34]);
        assert_eq!(effect, None);
        assert_eq!(record.event_status, 0xa0cd);
        assert_eq!(record.event_enable, 0x34);
        let (record, _) = record.write(3, &[0x12]);
        assert_eq!(record.event_enable, 0x1234);
        let (record, _) = record.write(4, &[0, 0]);
        assert_eq!(record.control, SCI_EN);
        let (record, _) = record.write(8, &[0; 4]);
        assert_eq!(record.ticks, 0x1234_5678);
        let mut data = [0; 2];
        record.read(9, &mut data);
        assert_eq!(data, [0x56, 0x34]);
        record.read(5, &mut data);
        assert_eq!(data, [0xff; 2]);
        let (unchanged, _) = record.write(3, &[0xff; 2]);
        assert_eq!(unchanged, record);
        let (record, effect) = record.write(5, &[0x34]);
        assert_eq!(effect, Some(BusEffect::PowerOff));
        assert_eq!(record.control, 0x3401);
    }

    #[test]
    fn pause_freezes_and_restore_continues_without_host_time() {
        let start = Instant::now();
        let active = Duration::from_nanos(987_654_321);
        let mut pm = Pm::new(start);
        assert!(pm.paused_record().is_err());
        pm.pause(start + active);
        let saved = pm.paused_record().unwrap();
        assert_eq!(saved, PmRecord::default().advance(active));
        assert_eq!(pm.record(start + Duration::from_secs(100)), saved);
        pm.pause(start + Duration::from_secs(100));
        assert_eq!(pm.paused_record().unwrap(), saved);
        let encoded = serde_json::to_vec(&saved).unwrap();
        let mut restored = Pm::restore(serde_json::from_slice(&encoded).unwrap()).unwrap();
        let resume_at = start + Duration::from_secs(1000);
        assert_eq!(restored.record(resume_at), saved);
        restored.resume(resume_at);
        restored.resume(resume_at + Duration::from_secs(1));
        assert_eq!(restored.record(resume_at), saved);
        let continued = Duration::from_nanos(123_456_789);
        restored.pause(resume_at + continued);
        assert_eq!(restored.paused_record().unwrap(), saved.advance(continued));
        assert_eq!(
            restored.paused_record().unwrap(),
            PmRecord::default().advance(active + continued)
        );
    }

    #[test]
    fn shell_reads_and_writes_advance_from_controlled_host_time() {
        let start = Instant::now();
        let mut pm = Pm::new(start);
        let first = Duration::from_nanos(123_456_789);
        let second = Duration::from_nanos(987_654_321);
        let mut data = [0; 4];
        pm.read(8, &mut data, start + first);
        assert_eq!(
            u32::from_le_bytes(data),
            PmRecord::default().advance(first).ticks
        );
        assert_eq!(pm.write(8, &[0xff; 4], start + first), None);
        assert_eq!(pm.write(2, &[0x34, 0x12], start + first), None);
        pm.read(8, &mut data, start + second);
        assert_eq!(
            u32::from_le_bytes(data),
            PmRecord::default().advance(second).ticks
        );
        pm.pause(start + second);
        let saved = pm.paused_record().unwrap();
        assert_eq!(saved.event_enable, 0x1234);
        assert_eq!(saved.ticks, PmRecord::default().advance(second).ticks);
        pm.read(0, &mut data, start + Duration::from_secs(100));
        assert_eq!(data, [0, 0, 0x34, 0x12]);
        assert_eq!(pm.paused_record().unwrap(), saved);
    }

    #[test]
    fn restore_rejects_invalid_clock_and_sci_state() {
        assert!(
            Pm::restore(PmRecord {
                control: 0,
                ..PmRecord::default()
            })
            .is_err()
        );
        assert!(
            Pm::restore(PmRecord {
                tick_remainder: 1_000_000_000,
                ..PmRecord::default()
            })
            .is_err()
        );
    }
}
