//! Scenario S4: replacing a memslot with a different backing while a guest reads it.
//!
//! 1. Verifies that KVM rejects changing `userspace_addr` in place (`EINVAL`) and rejects creating
//!    an overlapping slot under another slot ID (`EEXIST`).
//! 2. Runs a tight 32-bit guest poll loop over GPA `0x20_0000` while the control thread repeatedly
//!    replaces slot 1 via `delete_memslot` + `set_memslot`, observing whether the transition hole
//!    surfaces as `MmioRead` exits and measuring ioctl latencies.

use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use iced_x86::code_asm::{dword_ptr, eax, ebx};
use primitive::{Gpa, GpaRange, MemslotId, PioPort, VcpuId};

use crate::kvm::{KickSignal, MemslotFlags, VcpuExit};
use crate::memlab::guest;
use crate::memlab::guest::{InitialSlot, Lab, PORT_REPORT};

const MIB: usize = 0x10_0000;
const SLOT0: MemslotId = MemslotId::new(0);
const SLOT1: MemslotId = MemslotId::new(1);
const TARGET_GPA: u64 = 0x20_0000;
const TARGET_LEN: u64 = 2 * MIB as u64;

const OLD: u32 = 0xaaaa_aaaa;
const NEW: u32 = 0xbbbb_bbbb;
const SENTINEL: u32 = 0x5e5e_5e5e;

struct S4Fixture {
    lab: Lab,
    code_ptr: NonNull<u8>,
    backing_a: NonNull<u8>,
    backing_b: NonNull<u8>,
    slot1_range: GpaRange,
}

fn setup_s4_fixture(name: &str) -> S4Fixture {
    let slot0_range = GpaRange::from_start_len(0.into(), MIB as u64).unwrap();
    let slot1_range = GpaRange::from_start_len(TARGET_GPA.into(), TARGET_LEN).unwrap();

    let (mut lab, ptrs) = Lab::new(
        name,
        (16 * MIB) as u64,
        16 * MIB,
        &[
            InitialSlot {
                slot: SLOT0,
                gpa: slot0_range,
                res_offset: 0,
                file_offset: 0,
            },
            InitialSlot {
                slot: SLOT1,
                gpa: slot1_range,
                res_offset: 0x20_0000,
                file_offset: 0x20_0000,
            },
        ],
        |_| {},
    );
    let code_ptr = ptrs[0];
    let backing_a = ptrs[1];
    let backing_b = lab.map_shared(0x80_0000, 0x40_0000, 2 * MIB);

    // SAFETY: `backing_a` and `backing_b` are distinct 2 MiB writable mappings and no vCPU runs.
    unsafe {
        guest::write_bytes(backing_a, 0, &OLD.to_le_bytes());
        guest::write_bytes(backing_b, 0, &NEW.to_le_bytes());
    }

    S4Fixture {
        lab,
        code_ptr,
        backing_a,
        backing_b,
        slot1_range,
    }
}

#[test]
fn kvm_rejects_in_place_backing_change() {
    let fixture = setup_s4_fixture("memlab-s4-reject");

    // SAFETY: `backing_b` is mapped for `slot1_range.len()` bytes for the lifetime of `fixture`.
    let in_place_err = unsafe {
        fixture.lab.vm().set_memslot(
            SLOT1,
            fixture.slot1_range,
            fixture.backing_b,
            MemslotFlags::default(),
        )
    }
    .expect_err("KVM must reject changing userspace_addr on an existing memslot");
    assert_eq!(
        in_place_err.source.errno(),
        libc::EINVAL,
        "expected EINVAL for in-place userspace_addr change, got {in_place_err:?}"
    );

    // SAFETY: `backing_b` is mapped for `slot1_range.len()` bytes for the lifetime of `fixture`.
    let overlap_err = unsafe {
        fixture.lab.vm().set_memslot(
            MemslotId::new(2),
            fixture.slot1_range,
            fixture.backing_b,
            MemslotFlags::default(),
        )
    }
    .expect_err("KVM must reject creating an overlapping memslot under a different slot ID");
    assert_eq!(
        overlap_err.source.errno(),
        libc::EEXIST,
        "expected EEXIST for overlapping memslot, got {overlap_err:?}"
    );
}

#[derive(Debug)]
enum VcpuEvent {
    Report(u32),
    Mmio,
}

fn median_and_max_us(samples: &mut [Duration]) -> (f64, f64) {
    assert!(!samples.is_empty());
    samples.sort_unstable();
    let mid = samples.len() / 2;
    let median = if samples.len().is_multiple_of(2) {
        (samples[mid - 1].as_secs_f64() + samples[mid].as_secs_f64()) * 0.5e6
    } else {
        samples[mid].as_secs_f64() * 1e6
    };
    let max = samples.last().unwrap().as_secs_f64() * 1e6;
    (median, max)
}

#[test]
fn replace_slot_while_guest_reads() {
    const ROUNDS: usize = 200;
    const TIMEOUT: Duration = Duration::from_secs(2);

    let signal = KickSignal::install().unwrap();
    let fixture = setup_s4_fixture("memlab-s4-probe");
    let entry: Gpa = 0x1000.into();

    let code = guest::assemble32(entry.raw(), |a| {
        let mut poll = a.create_label();
        a.mov(ebx, 0_u32)?;
        a.set_label(&mut poll)?;
        a.mov(eax, dword_ptr(u32::try_from(TARGET_GPA).unwrap()))?;
        a.cmp(eax, ebx)?;
        a.je(poll)?;
        a.mov(ebx, eax)?;
        guest::emit_out_eax(a, PORT_REPORT)?;
        a.jmp(poll)
    });
    // SAFETY: `code_ptr` maps `[0, 0x10_0000)` and no vCPU is running yet.
    unsafe { guest::write_bytes(fixture.code_ptr, 0x1000, &code) };

    let vcpu = fixture.lab.create_vcpu(VcpuId::new(0), entry);
    let stop = AtomicBool::new(false);
    let (kicker_tx, kicker_rx) = mpsc::channel();
    let (event_tx, event_rx) = mpsc::channel();

    thread::scope(|s| {
        let vcpu_handle = s.spawn(|| {
            let (mut bound, kicker) = vcpu.bind_to_current_thread(signal).unwrap();
            kicker_tx.send(kicker).unwrap();

            loop {
                match bound.run().unwrap() {
                    VcpuExit::IoOut { port, data } if port == PioPort::new(PORT_REPORT) => {
                        let bytes: [u8; 4] = data.try_into().expect("4-byte report");
                        event_tx
                            .send(VcpuEvent::Report(u32::from_le_bytes(bytes)))
                            .unwrap();
                    }
                    VcpuExit::MmioRead { addr, data } if addr == TARGET_GPA.into() => {
                        assert_eq!(data.len(), 4);
                        data.copy_from_slice(&SENTINEL.to_le_bytes());
                        event_tx.send(VcpuEvent::Mmio).unwrap();
                    }
                    VcpuExit::Interrupted => {
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                    }
                    other => panic!("unexpected vCPU exit in S4: {other:?}"),
                }
            }
        });

        let kicker = kicker_rx.recv_timeout(TIMEOUT).unwrap();

        // Wait for the initial observation of `OLD` before starting replacements.
        match event_rx.recv_timeout(TIMEOUT).unwrap() {
            VcpuEvent::Report(v) => {
                assert_eq!(v, OLD, "expected initial report OLD ({OLD:#x}), got {v:#x}");
            }
            other => panic!("expected initial Report(OLD), got {other:?}"),
        }

        let mut delete_durs = Vec::with_capacity(ROUNDS);
        let mut set_durs = Vec::with_capacity(ROUNDS);
        let mut rounds_with_hole = 0_usize;
        let mut total_mmio = 0_usize;
        let mut max_mmio_per_round = 0_usize;

        for round in 0..ROUNDS {
            let (expected_new, next_backing) = if round.is_multiple_of(2) {
                (NEW, fixture.backing_b)
            } else {
                (OLD, fixture.backing_a)
            };

            let t0 = Instant::now();
            fixture.lab.vm().delete_memslot(SLOT1).unwrap();
            delete_durs.push(t0.elapsed());

            let t1 = Instant::now();
            // SAFETY: `next_backing` stays mapped inside `fixture.lab` until `vm` is dropped.
            unsafe {
                fixture.lab.vm().set_memslot(
                    SLOT1,
                    fixture.slot1_range,
                    next_backing,
                    MemslotFlags::default(),
                )
            }
            .unwrap();
            set_durs.push(t1.elapsed());

            let deadline = Instant::now() + TIMEOUT;
            let mut round_reports = Vec::new();
            let mut round_mmio = 0_usize;

            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(
                    !remaining.is_zero(),
                    "timed out on round {round} waiting for {expected_new:#x}; \
                     reports so far: {round_reports:#x?}, mmio: {round_mmio}"
                );
                match event_rx.recv_timeout(remaining).unwrap() {
                    VcpuEvent::Mmio => round_mmio += 1,
                    VcpuEvent::Report(v) => {
                        round_reports.push(v);
                        if v == expected_new {
                            break;
                        }
                        assert_eq!(
                            v, SENTINEL,
                            "round {round}: unexpected report {v:#x} (expected {expected_new:#x} \
                             or SENTINEL {SENTINEL:#x}); sequence: {round_reports:#x?}"
                        );
                    }
                }
            }

            assert!(
                round_reports == [expected_new] || round_reports == [SENTINEL, expected_new],
                "round {round}: invalid report sequence {round_reports:#x?} \
                 (expected [{expected_new:#x}] or [{SENTINEL:#x}, {expected_new:#x}])"
            );

            if round_reports.len() == 2 {
                rounds_with_hole += 1;
            }
            total_mmio += round_mmio;
            max_mmio_per_round = max_mmio_per_round.max(round_mmio);
        }

        let (del_med, del_max) = median_and_max_us(&mut delete_durs);
        let (set_med, set_max) = median_and_max_us(&mut set_durs);
        eprintln!(
            "[S4] rounds={ROUNDS} hole_observed={rounds_with_hole}/{ROUNDS} \
             total_mmio={total_mmio} max_mmio_per_round={max_mmio_per_round} \
             delete_us(med={del_med:.1}, max={del_max:.1}) \
             set_us(med={set_med:.1}, max={set_max:.1})"
        );

        stop.store(true, Ordering::Release);
        assert!(kicker.kick(), "vCPU thread exited unexpectedly before stop");
        vcpu_handle.join().unwrap();
    });
}
