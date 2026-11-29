use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::{CONTROL_POLL, Control, Gsi, IrqLines, RunState, lock};

pub const TIMER_HZ: u32 = 1_193_182;
const SECOND: u128 = 1_000_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Access {
    Low,
    High,
    Word,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mode {
    Terminal,
    Retrigger,
    Rate,
    Square,
    Strobe,
    TriggeredStrobe,
}

impl Mode {
    fn bits(self) -> u8 {
        match self {
            Self::Terminal => 0,
            Self::Retrigger => 1,
            Self::Rate => 2,
            Self::Square => 3,
            Self::Strobe => 4,
            Self::TriggeredStrobe => 5,
        }
    }

    fn periodic(self) -> bool {
        matches!(self, Self::Rate | Self::Square)
    }

    fn triggered(self) -> bool {
        matches!(self, Self::Retrigger | Self::TriggeredStrobe)
    }

    fn strobe(self) -> bool {
        matches!(self, Self::Strobe | Self::TriggeredStrobe)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Numbering {
    Binary,
    Bcd,
}

impl Numbering {
    fn modulus(self) -> u32 {
        match self {
            Self::Binary => 65_536,
            Self::Bcd => 10_000,
        }
    }

    fn decode(self, raw: u16) -> u32 {
        let value = match self {
            Self::Binary => u32::from(raw),
            Self::Bcd => (0..4).fold(0, |n, i| {
                n + u32::from((raw >> (4 * i)) & 15) % 10 * 10u32.pow(i)
            }),
        };
        if value == 0 { self.modulus() } else { value }
    }

    fn encode(self, count: u32) -> u16 {
        let count = count % self.modulus();
        match self {
            Self::Binary => count as u16,
            Self::Bcd => (0..4).fold(0, |n, i| {
                n | (((count / 10u32.pow(i)) % 10) as u16) << (4 * i)
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Gate {
    Low,
    High,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Counter {
    Waiting { reload: u32 },
    Armed { reload: u32, phase: u32 },
    Elapsed { reload: u32, phase: u32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CountState {
    Unloaded,
    LowByte(u8),
    Loaded(Counter),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReadPhase {
    First,
    High,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CountLatch {
    Low(u8),
    High(u8),
    Word(u16),
    WordHigh(u8),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Channel {
    pub access: Access,
    pub mode: Mode,
    pub numbering: Numbering,
    pub gate: Gate,
    pub count: CountState,
    pub read_phase: ReadPhase,
    pub count_latch: Option<CountLatch>,
    pub status_latch: Option<u8>,
}

impl Channel {
    fn new(gate: Gate) -> Self {
        Self {
            access: Access::Word,
            mode: Mode::Terminal,
            numbering: Numbering::Binary,
            gate,
            count: CountState::Unloaded,
            read_phase: ReadPhase::First,
            count_latch: None,
            status_latch: None,
        }
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.access == Access::Word || self.read_phase == ReadPhase::First,
            "invalid PIT read phase"
        );
        ensure!(
            !matches!(self.count, CountState::LowByte(_)) || self.access == Access::Word,
            "invalid PIT write phase"
        );
        if let Some(latch) = self.count_latch {
            ensure!(
                matches!(
                    (self.access, latch),
                    (Access::Low, CountLatch::Low(_))
                        | (Access::High, CountLatch::High(_))
                        | (Access::Word, CountLatch::Word(_) | CountLatch::WordHigh(_))
                ),
                "invalid PIT count latch"
            );
        }
        if let Some(status) = self.status_latch {
            ensure!(
                (status >> 4) & 3 != 0 && (status >> 1) & 7 <= 5,
                "invalid PIT status latch"
            );
        }
        if let CountState::Loaded(counter) = self.count {
            let reload = match counter {
                Counter::Waiting { reload } => {
                    ensure!(self.mode.triggered(), "invalid PIT trigger wait");
                    reload
                }
                Counter::Armed { reload, phase } => {
                    ensure!(
                        phase < reload.saturating_add(u32::from(self.mode.strobe())),
                        "invalid PIT armed phase"
                    );
                    reload
                }
                Counter::Elapsed { reload, phase } => {
                    ensure!(
                        !self.mode.periodic() && phase < self.numbering.modulus(),
                        "invalid PIT elapsed phase"
                    );
                    reload
                }
            };
            ensure!(
                (1..=self.numbering.modulus()).contains(&reload),
                "invalid PIT reload"
            );
        }
        Ok(())
    }

    fn output(&self) -> bool {
        if self.mode.periodic() && self.gate == Gate::Low {
            return true;
        }
        match self.count {
            CountState::Loaded(Counter::Armed { reload, phase }) => match self.mode {
                Mode::Terminal | Mode::Retrigger => false,
                Mode::Rate => phase != reload - 1,
                Mode::Square => phase < reload.div_ceil(2),
                Mode::Strobe | Mode::TriggeredStrobe => phase != reload,
            },
            CountState::Loaded(Counter::Elapsed { .. } | Counter::Waiting { .. }) => true,
            CountState::Unloaded | CountState::LowByte(_) => self.mode != Mode::Terminal,
        }
    }

    fn raw_count(&self) -> u16 {
        let count = match self.count {
            CountState::Loaded(Counter::Waiting { reload }) => reload,
            CountState::Loaded(Counter::Armed { reload, phase }) => {
                if self.mode == Mode::Square {
                    let high = reload.div_ceil(2);
                    if phase < high {
                        if phase == 0 {
                            reload
                        } else {
                            2 * (high - phase)
                        }
                    } else {
                        2 * (reload - phase)
                    }
                } else {
                    reload.saturating_sub(phase)
                }
            }
            CountState::Loaded(Counter::Elapsed { reload, phase }) => {
                (reload + self.numbering.modulus() - phase) % self.numbering.modulus()
            }
            CountState::Unloaded | CountState::LowByte(_) => 0,
        };
        self.numbering.encode(count)
    }

    fn status(&self) -> u8 {
        let null = !matches!(
            self.count,
            CountState::Loaded(Counter::Armed { .. } | Counter::Elapsed { .. })
        );
        (u8::from(self.output()) << 7)
            | (u8::from(null) << 6)
            | (match self.access {
                Access::Low => 1,
                Access::High => 2,
                Access::Word => 3,
            } << 4)
            | (self.mode.bits() << 1)
            | u8::from(self.numbering == Numbering::Bcd)
    }

    fn latch_count(&mut self) {
        if self.count_latch.is_none() {
            let count = self.raw_count();
            self.count_latch = Some(match self.access {
                Access::Low => CountLatch::Low(count as u8),
                Access::High => CountLatch::High((count >> 8) as u8),
                Access::Word => CountLatch::Word(count),
            });
        }
    }

    fn read(&mut self) -> u8 {
        if let Some(status) = self.status_latch.take() {
            return status;
        }
        if let Some(latch) = self.count_latch.take() {
            return match latch {
                CountLatch::Low(byte) | CountLatch::High(byte) | CountLatch::WordHigh(byte) => byte,
                CountLatch::Word(count) => {
                    self.count_latch = Some(CountLatch::WordHigh((count >> 8) as u8));
                    count as u8
                }
            };
        }
        let count = self.raw_count();
        match self.access {
            Access::Low => count as u8,
            Access::High => (count >> 8) as u8,
            Access::Word => match self.read_phase {
                ReadPhase::First => {
                    self.read_phase = ReadPhase::High;
                    count as u8
                }
                ReadPhase::High => {
                    self.read_phase = ReadPhase::First;
                    (count >> 8) as u8
                }
            },
        }
    }

    fn write(&mut self, byte: u8) {
        let raw = match self.access {
            Access::Low => u16::from(byte),
            Access::High => u16::from(byte) << 8,
            Access::Word => match self.count {
                CountState::LowByte(low) => u16::from_le_bytes([low, byte]),
                _ => {
                    self.count = CountState::LowByte(byte);
                    return;
                }
            },
        };
        let reload = self.numbering.decode(raw);
        self.count = CountState::Loaded(if self.mode.triggered() {
            Counter::Waiting { reload }
        } else {
            Counter::Armed { reload, phase: 0 }
        });
    }

    fn set_gate(&mut self, gate: Gate) {
        let rising = self.gate == Gate::Low && gate == Gate::High;
        self.gate = gate;
        if rising
            && (self.mode.triggered() || self.mode.periodic())
            && let CountState::Loaded(counter) = self.count
        {
            let reload = match counter {
                Counter::Waiting { reload }
                | Counter::Armed { reload, .. }
                | Counter::Elapsed { reload, .. } => reload,
            };
            self.count = CountState::Loaded(Counter::Armed { reload, phase: 0 });
        }
    }

    fn advance(&mut self, ticks: u128) -> bool {
        if ticks == 0 || (self.gate == Gate::Low && !self.mode.triggered()) {
            return false;
        }
        match self.count {
            CountState::Loaded(Counter::Armed { reload, phase }) => {
                let total = u128::from(phase) + ticks;
                if self.mode.periodic() {
                    self.count = CountState::Loaded(Counter::Armed {
                        reload,
                        phase: (total % u128::from(reload)) as u32,
                    });
                    total >= u128::from(reload)
                } else if total >= u128::from(reload) + u128::from(self.mode.strobe()) {
                    self.count = CountState::Loaded(Counter::Elapsed {
                        reload,
                        phase: (total % u128::from(self.numbering.modulus())) as u32,
                    });
                    true
                } else {
                    self.count = CountState::Loaded(Counter::Armed {
                        reload,
                        phase: total as u32,
                    });
                    false
                }
            }
            CountState::Loaded(Counter::Elapsed { reload, phase }) => {
                self.count = CountState::Loaded(Counter::Elapsed {
                    reload,
                    phase: ((u128::from(phase) + ticks) % u128::from(self.numbering.modulus()))
                        as u32,
                });
                false
            }
            _ => false,
        }
    }

    fn next_edge(&self) -> Option<u32> {
        if self.gate == Gate::Low && !self.mode.triggered() {
            return None;
        }
        match self.count {
            CountState::Loaded(Counter::Armed { reload, phase }) => {
                Some(reload + u32::from(self.mode.strobe()) - phase)
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Publication {
    Idle,
    Ready,
    Asserted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PitRecord {
    pub ticks: u64,
    pub tick_remainder: u32,
    pub channels: [Channel; 3],
    pub speaker: u8,
    pub publication: Publication,
}

impl Default for PitRecord {
    fn default() -> Self {
        Self {
            ticks: 0,
            tick_remainder: 0,
            channels: [
                Channel::new(Gate::High),
                Channel::new(Gate::High),
                Channel::new(Gate::Low),
            ],
            speaker: 0,
            publication: Publication::Idle,
        }
    }
}

impl PitRecord {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            u128::from(self.tick_remainder) < SECOND,
            "invalid PIT fractional tick"
        );
        ensure!(
            self.speaker & !15 == 0
                && (self.speaker & 1 != 0) == (self.channels[2].gate == Gate::High),
            "invalid PIT speaker gate"
        );
        ensure!(
            self.channels[..2].iter().all(|c| c.gate == Gate::High),
            "invalid fixed PIT gate"
        );
        ensure!(
            self.publication != Publication::Asserted,
            "PIT IRQ publication incomplete"
        );
        for channel in &self.channels {
            channel.validate()?;
        }
        Ok(())
    }

    pub fn advance(&self, elapsed: Duration) -> Self {
        let mut next = self.clone();
        let numerator = elapsed.as_nanos() * u128::from(TIMER_HZ) + u128::from(self.tick_remainder);
        let ticks = numerator / SECOND;
        next.ticks = next.ticks.wrapping_add(ticks as u64);
        next.tick_remainder = (numerator % SECOND) as u32;
        for (index, channel) in next.channels.iter_mut().enumerate() {
            if channel.advance(ticks) && index == 0 && next.publication == Publication::Idle {
                next.publication = Publication::Ready;
            }
        }
        next
    }

    fn read(&mut self, port: u16) -> u8 {
        match port {
            0..=2 => self.channels[usize::from(port)].read(),
            4 => {
                self.speaker
                    | (u8::from(self.channels[2].output()) << 5)
                    | ((((self.ticks / 18) & 1) as u8) << 4)
            }
            _ => 0xff,
        }
    }

    fn write(&mut self, port: u16, byte: u8) {
        match port {
            0..=2 => self.channels[usize::from(port)].write(byte),
            3 => {
                let select = byte >> 6;
                if select == 3 {
                    for (index, channel) in self.channels.iter_mut().enumerate() {
                        if byte & (2 << index) == 0 {
                            continue;
                        }
                        if byte & 0x20 == 0 {
                            channel.latch_count();
                        }
                        if byte & 0x10 == 0 && channel.status_latch.is_none() {
                            channel.status_latch = Some(channel.status());
                        }
                    }
                } else {
                    let channel = &mut self.channels[usize::from(select)];
                    if byte & 0x30 == 0 {
                        channel.latch_count();
                    } else {
                        *channel = Channel {
                            access: match (byte >> 4) & 3 {
                                1 => Access::Low,
                                2 => Access::High,
                                _ => Access::Word,
                            },
                            mode: match (byte >> 1) & 7 {
                                0 => Mode::Terminal,
                                1 => Mode::Retrigger,
                                2 | 6 => Mode::Rate,
                                3 | 7 => Mode::Square,
                                4 => Mode::Strobe,
                                _ => Mode::TriggeredStrobe,
                            },
                            numbering: if byte & 1 == 0 {
                                Numbering::Binary
                            } else {
                                Numbering::Bcd
                            },
                            ..Channel::new(channel.gate)
                        };
                    }
                }
            }
            4 => {
                self.speaker = byte & 15;
                self.channels[2].set_gate(if byte & 1 == 0 { Gate::Low } else { Gate::High });
            }
            _ => {}
        }
    }

    fn wait(&self) -> Option<Duration> {
        if self.publication != Publication::Idle {
            return Some(Duration::ZERO);
        }
        self.channels[0].next_edge().map(|ticks| {
            let numerator = u128::from(ticks) * SECOND - u128::from(self.tick_remainder);
            Duration::from_nanos(numerator.div_ceil(u128::from(TIMER_HZ)) as u64)
        })
    }
}

enum Clock {
    Running(Instant),
    Paused,
}

pub(super) struct Pit {
    record: PitRecord,
    clock: Clock,
    fault: Option<String>,
}

impl Pit {
    pub fn new(now: Instant) -> Self {
        Self {
            record: PitRecord::default(),
            clock: Clock::Running(now),
            fault: None,
        }
    }

    pub fn restore(record: PitRecord) -> Result<Self> {
        record.validate()?;
        Ok(Self {
            record,
            clock: Clock::Paused,
            fault: None,
        })
    }

    fn sync(&mut self, now: Instant) {
        if let Clock::Running(since) = self.clock {
            self.record = self.record.advance(now.duration_since(since));
            self.clock = Clock::Running(now);
        }
    }

    pub fn pause(&mut self, now: Instant) {
        self.sync(now);
        self.clock = Clock::Paused;
    }

    pub fn paused_record(&self) -> Result<PitRecord> {
        ensure!(
            matches!(self.clock, Clock::Paused),
            "pause PIT before recording"
        );
        ensure!(self.fault.is_none(), "PIT worker failed: {:?}", self.fault);
        self.record.validate()?;
        Ok(self.record.clone())
    }

    pub fn resume(&mut self, now: Instant) {
        self.clock = Clock::Running(now);
    }

    pub fn fault(&self) -> Option<&str> {
        self.fault.as_deref()
    }

    pub fn read(&mut self, port: u16, now: Instant) -> u8 {
        self.sync(now);
        self.record.read(port)
    }

    pub fn write(&mut self, port: u16, byte: u8, now: Instant) {
        self.sync(now);
        self.record.write(port, byte);
    }

    fn publish(&mut self, irq: &IrqLines, gsi: Gsi) -> Result<()> {
        if self.record.publication == Publication::Ready {
            irq.set_line(gsi.0, true)?;
            self.record.publication = Publication::Asserted;
        }
        if self.record.publication == Publication::Asserted {
            irq.set_line(gsi.0, false)?;
            self.record.publication = Publication::Idle;
        }
        Ok(())
    }
}

pub(super) struct PitWorker {
    pub device: Arc<Mutex<Pit>>,
    pub control: Arc<Control>,
    pub thread: Option<JoinHandle<()>>,
}

impl PitWorker {
    pub fn spawn(pit: Pit, state: RunState, irq: Arc<IrqLines>, gsi: Gsi) -> Result<Self> {
        let device = Arc::new(Mutex::new(pit));
        let control = Arc::new(Control::new(state));
        let worker_device = device.clone();
        let worker_control = control.clone();
        let thread = thread::Builder::new()
            .name("pit-worker".into())
            .spawn(move || {
                loop {
                    let Ok(mut state) = lock(&worker_control.state) else {
                        return;
                    };
                    while *state == RunState::Paused && !worker_control.stopping() {
                        let Ok((next, _)) = worker_control.wake.wait_timeout(state, CONTROL_POLL)
                        else {
                            return;
                        };
                        state = next;
                    }
                    if *state == RunState::Stopping || worker_control.stopping() {
                        return;
                    }
                    let Ok(mut pit) = lock(&worker_device) else {
                        return;
                    };
                    if worker_control.stopping() {
                        return;
                    }
                    pit.sync(Instant::now());
                    if let Err(error) = pit.publish(&irq, gsi) {
                        pit.fault = Some(format!("{error:#}"));
                        return;
                    }
                    let wait = pit.record.wait();
                    drop(pit);
                    if worker_control.stopping() {
                        return;
                    }
                    // A lock-free stop notification can precede this wait. Cap only
                    // idle observation latency, not the duration of KVM_IRQ_LINE.
                    let wait = wait.unwrap_or(CONTROL_POLL).min(CONTROL_POLL);
                    if worker_control.wake.wait_timeout(state, wait).is_err() {
                        return;
                    }
                }
            })
            .context("spawn PIT worker")?;
        Ok(Self {
            device,
            control,
            thread: Some(thread),
        })
    }

    pub fn close_admission(&self) {
        *self.control.state.lock().unwrap_or_else(|e| e.into_inner()) = RunState::Paused;
        self.control.wake.notify_all();
    }

    pub fn drain(&self) {
        drop(self.device.lock().unwrap_or_else(|e| e.into_inner()));
    }

    pub fn request_stop(&self) {
        self.control.request_stop();
    }

    pub fn join(&mut self) -> Result<()> {
        if let Some(thread) = self.thread.take() {
            thread
                .join()
                .map_err(|_| anyhow::anyhow!("PIT worker panicked"))?;
        }
        Ok(())
    }
}

impl Drop for PitWorker {
    fn drop(&mut self) {
        // The actual thread retains Pit and the IRQ fd through publication.
        self.request_stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loaded(mode: u8, count: u16) -> PitRecord {
        let mut record = PitRecord::default();
        record.write(3, 0x30 | (mode << 1));
        for byte in count.to_le_bytes() {
            record.write(0, byte);
        }
        record
    }

    fn ticks(record: &PitRecord, ticks: u64) -> PitRecord {
        record.advance(Duration::from_nanos(
            (u128::from(ticks) * SECOND).div_ceil(u128::from(TIMER_HZ)) as u64,
        ))
    }

    #[test]
    fn word_load_latches_readback_and_mode_write_stops_old_count() {
        let mut record = PitRecord::default();
        record.write(3, 0x30);
        record.write(0, 0x34);
        assert_eq!(record.channels[0].count, CountState::LowByte(0x34));
        assert_ne!(record.channels[0].status() & 0x40, 0);
        record.write(0, 0x12);
        assert_eq!(record.channels[0].raw_count(), 0x1234);
        record.write(3, 0xc2);
        let status = record.channels[0].status();
        record = ticks(&record, 10);
        assert_eq!(record.read(0), status);
        assert_eq!(record.read(0), 0x34);
        assert_eq!(record.read(0), 0x12);
        assert_eq!(record.channels[0].raw_count(), 0x122a);
        record.write(3, 0x30);
        assert_eq!(record.channels[0].count, CountState::Unloaded);
        assert_eq!(ticks(&record, 100_000).publication, Publication::Idle);
        record.validate().unwrap();
    }

    #[test]
    fn binary_zero_bcd_range_byte_access_and_mode_aliases() {
        assert_eq!(loaded(0, 0).channels[0].raw_count(), 0);
        let mut record = PitRecord::default();
        for (control, bytes, expected) in [
            (0x11, vec![0x99], 99),
            (0x21, vec![0x12], 1200),
            (0x31, vec![0x99, 0x99], 9999),
            (0x31, vec![0, 0], 10_000),
            (0x31, vec![0xff, 0xff], 5555),
        ] {
            record.write(3, control);
            for byte in bytes {
                record.write(0, byte);
            }
            assert_eq!(
                record.channels[0].count,
                CountState::Loaded(Counter::Armed {
                    reload: expected,
                    phase: 0
                })
            );
            record.validate().unwrap();
        }
        assert_eq!(loaded(6, 100).channels[0].mode, Mode::Rate);
        assert_eq!(loaded(7, 100).channels[0].mode, Mode::Square);
    }

    #[test]
    fn phase_fraction_and_obligations_obey_split_law() {
        for mode in 0..=5 {
            let record = loaded(mode, 317);
            for (a, b) in [
                (1, 2),
                (123_456_789, 987_654_321),
                (1_000_000_000, 90_000_000_000),
            ] {
                let a = Duration::from_nanos(a);
                let b = Duration::from_nanos(b);
                assert_eq!(record.advance(a).advance(b), record.advance(a + b));
            }
            let maximum = record.advance(Duration::MAX);
            maximum.validate().unwrap();
        }
    }

    #[test]
    fn terminal_completion_is_once_and_periodic_modes_keep_progressing() {
        let armed = loaded(0, 100);
        assert_eq!(ticks(&armed, 99).publication, Publication::Idle);
        let mut elapsed = ticks(&armed, 100);
        assert_eq!(elapsed.publication, Publication::Ready);
        elapsed.publication = Publication::Idle;
        assert_eq!(ticks(&elapsed, 10_000).publication, Publication::Idle);
        for mode in [2, 3] {
            let mut periodic = ticks(&loaded(mode, 100), 350);
            assert_eq!(periodic.publication, Publication::Ready);
            assert_eq!(
                periodic.channels[0].count,
                CountState::Loaded(Counter::Armed {
                    reload: 100,
                    phase: 50
                })
            );
            periodic.publication = Publication::Idle;
            assert_eq!(ticks(&periodic, 100).publication, Publication::Ready);
        }
    }

    #[test]
    fn speaker_output_gate_and_triggered_strobes() {
        for mode in 0..=5 {
            let mut record = PitRecord::default();
            record.write(3, 0xb0 | (mode << 1));
            record.write(2, 10);
            record.write(2, 0);
            record = ticks(&record, 20);
            assert!(matches!(
                record.channels[2].count,
                CountState::Loaded(Counter::Waiting { .. } | Counter::Armed { phase: 0, .. })
            ));
            record.write(4, 3);
            assert_eq!(record.read(4) & 3, 3);
            record = ticks(&record, 10);
            assert_eq!(record.channels[2].output(), matches!(mode, 0..=3));
            record = ticks(&record, 1);
            assert!(record.channels[2].output());
            record.write(4, 2);
            record.write(4, 3);
            if [1, 2, 3, 5].contains(&mode) {
                assert!(matches!(
                    record.channels[2].count,
                    CountState::Loaded(Counter::Armed { phase: 0, .. })
                ));
            }
            record.validate().unwrap();
        }
    }

    #[test]
    fn paused_serialization_retains_remaining_and_completed_one_shots() {
        let start = Instant::now();
        for count in [
            CountState::Loaded(Counter::Armed {
                reload: 60_000,
                phase: 17_000,
            }),
            CountState::Loaded(Counter::Elapsed {
                reload: 60_000,
                phase: 63_000,
            }),
        ] {
            let mut record = loaded(0, 60_000);
            record.channels[0].count = count;
            let mut pit = Pit::restore(record.clone()).unwrap();
            pit.pause(start + Duration::from_secs(60));
            assert_eq!(pit.paused_record().unwrap(), record);
            let encoded = serde_json::to_vec(&record).unwrap();
            let mut restored = Pit::restore(serde_json::from_slice(&encoded).unwrap()).unwrap();
            assert_eq!(restored.read(3, start + Duration::from_secs(600)), 0xff);
            assert_eq!(restored.paused_record().unwrap(), record);
            restored.resume(start);
            restored.pause(start + Duration::from_nanos(123_456));
            assert_eq!(
                restored.paused_record().unwrap(),
                record.advance(Duration::from_nanos(123_456))
            );
        }
    }

    #[test]
    fn paused_partial_access_and_repeated_thaw_keep_fractional_ticks() {
        let mut record = PitRecord::default();
        record.write(3, 0x30);
        record.write(0, 0x34);
        let encoded = serde_json::to_vec(&record).unwrap();
        let mut pit = Pit::restore(serde_json::from_slice(&encoded).unwrap()).unwrap();
        let start = Instant::now();
        pit.write(0, 0x12, start);
        assert_eq!(pit.paused_record().unwrap().channels[0].raw_count(), 0x1234);
        let initial = pit.paused_record().unwrap();
        let mut active = Duration::ZERO;
        let mut now = start;
        for nanos in 1..=1000 {
            now += Duration::from_secs(1);
            pit.resume(now);
            let elapsed = Duration::from_nanos(nanos);
            active += elapsed;
            now += elapsed;
            pit.pause(now);
            pit.pause(now + Duration::from_secs(1));
            assert_eq!(pit.paused_record().unwrap(), initial.advance(active));
        }
        pit.write(3, 0xc2, now);
        let status = pit.read(0, now);
        let low = pit.read(0, now);
        let saved = pit.paused_record().unwrap();
        let encoded = serde_json::to_vec(&saved).unwrap();
        let mut replay = Pit::restore(serde_json::from_slice(&encoded).unwrap()).unwrap();
        assert_eq!(status & 0x3f, 0x30);
        assert_eq!(
            u16::from_le_bytes([low, replay.read(0, now)]),
            saved.channels[0].raw_count()
        );
    }

    #[test]
    fn real_kvm_irq_failure_keeps_unpublished_obligation_and_stops_worker() {
        let vm = kvm_ioctls::Kvm::new().unwrap().create_vm().unwrap();
        let irq = Arc::new(IrqLines::new(&vm).unwrap());
        let record = ticks(&loaded(0, 100), 100);
        assert_eq!(record.publication, Publication::Ready);
        let mut pit = Pit::restore(record.clone()).unwrap();
        assert!(pit.publish(&irq, Gsi(0)).is_err());
        assert_eq!(pit.paused_record().unwrap(), record);
        let mut worker = PitWorker::spawn(pit, RunState::Running, irq, Gsi(0)).unwrap();
        let until = Instant::now() + Duration::from_secs(2);
        while !worker.thread.as_ref().unwrap().is_finished() {
            assert!(
                Instant::now() < until,
                "PIT worker did not report IRQ failure"
            );
            thread::yield_now();
        }
        worker.close_admission();
        worker.drain();
        assert!(lock(&worker.device).unwrap().paused_record().is_err());
        worker.thread.take().unwrap().join().unwrap();
        let start = Instant::now();
        drop(worker);
        assert!(start.elapsed() < Duration::from_secs(1));
        vm.create_irq_chip().unwrap();
        let worker = PitWorker::spawn(
            Pit::new(start),
            RunState::Running,
            Arc::new(IrqLines::new(&vm).unwrap()),
            Gsi(0),
        )
        .unwrap();
        drop(worker);
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn corrupt_records_cannot_reach_counter_arithmetic() {
        for case in 0..7 {
            let mut record = loaded(0, 100);
            match case {
                0 => record.tick_remainder = 1_000_000_000,
                1 => {
                    record.channels[0].count = CountState::Loaded(Counter::Armed {
                        reload: u32::MAX,
                        phase: 0,
                    })
                }
                2 => {
                    record.channels[0].count = CountState::Loaded(Counter::Armed {
                        reload: 100,
                        phase: 100,
                    })
                }
                3 => {
                    record.channels[0].count = CountState::Loaded(Counter::Waiting { reload: 100 })
                }
                4 => record.channels[0].gate = Gate::Low,
                5 => record.speaker = 1,
                _ => record.publication = Publication::Asserted,
            }
            assert!(Pit::restore(record).is_err());
        }
    }
}
