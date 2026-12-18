//! Scenario S8 (partial): `KVM_X86_QUIRK_SLOT_ZAP_ALL` refault cost and memslot update scaling.
//!
//! 1. Measures the cost of sweeping a 256 MiB memslot before and after deleting/re-adding an
//!    unrelated 2 MiB memslot, comparing default KVM quirks against `disable_slot_zap_all()`.
//! 2. Measures `set_memslot` / `delete_memslot` latency as existing slot count scales from 1 to
//!    509 (classic pre-5.17 limit) under both quirk configurations.

use std::time::{Duration, Instant};

use kvm_ioctls::Cap;
use primitive::{Gpa, GpaRange, MemslotId, VcpuId};

use crate::kvm::{KvmContext, KvmVm, MemslotFlags};
use crate::memlab::backing::{Reservation, SealedMemfd};
use crate::memlab::guest::{InitialSlot, Lab};
use crate::memlab::interp::Interp;
use crate::memlab::{guest, interp};

const MIB: usize = 0x10_0000;
const ENTRY: Gpa = Gpa::new(0x1000);
// Test-only 4 KiB stride matching x86-64 guest base pages.
const GUEST_PAGE: u32 = 0x1000;

#[derive(Clone, Copy)]
enum QuirkConfig {
    Default,
    SlotZapAllDisabled,
}

impl QuirkConfig {
    fn label(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::SlotZapAllDisabled => "slot_zap_all_disabled",
        }
    }
}

fn median_duration(samples: &mut [Duration]) -> Duration {
    assert!(!samples.is_empty());
    samples.sort_unstable();
    let mid = samples.len() / 2;
    if samples.len().is_multiple_of(2) {
        (samples[mid - 1] + samples[mid]) / 2
    } else {
        samples[mid]
    }
}

fn median_and_max_us(samples: &mut [Duration]) -> (f64, f64) {
    let med = median_duration(samples).as_secs_f64() * 1e6;
    let max = samples.last().unwrap().as_secs_f64() * 1e6;
    (med, max)
}

fn run_s8a(config: QuirkConfig) {
    const CODE_LEN: usize = MIB;
    const SWEEP_LEN: usize = 256 * MIB;
    const PROBE_LEN: usize = 2 * MIB;
    const TOTAL_LEN: usize = CODE_LEN + SWEEP_LEN + PROBE_LEN;

    const SWEEP_START: Gpa = Gpa::new(0x1000_0000);
    const SWEEP_END: Gpa = Gpa::new(0x1000_0000 + SWEEP_LEN as u64);
    const PROBE_START: Gpa = Gpa::new(0x3000_0000);
    const PROBE_SLOT: MemslotId = MemslotId::new(2);

    const WARM_SWEEPS: usize = 3;
    const ROUNDS: usize = 5;

    let probe_range = GpaRange::from_start_len(PROBE_START, PROBE_LEN as u64).unwrap();

    let (lab, ptrs) = Lab::new(
        "memlab-s8a",
        TOTAL_LEN as u64,
        TOTAL_LEN,
        &[
            InitialSlot {
                slot: MemslotId::new(0),
                gpa: GpaRange::from_start_len(0.into(), CODE_LEN as u64).unwrap(),
                res_offset: 0,
                file_offset: 0,
            },
            InitialSlot {
                slot: MemslotId::new(1),
                gpa: GpaRange::from_start_len(SWEEP_START, SWEEP_LEN as u64).unwrap(),
                res_offset: CODE_LEN,
                file_offset: CODE_LEN as u64,
            },
            InitialSlot {
                slot: PROBE_SLOT,
                gpa: probe_range,
                res_offset: CODE_LEN + SWEEP_LEN,
                file_offset: (CODE_LEN + SWEEP_LEN) as u64,
            },
        ],
        |vm| {
            if matches!(config, QuirkConfig::SlotZapAllDisabled) {
                vm.disable_slot_zap_all().unwrap();
            }
        },
    );

    let code = interp::program(ENTRY);
    // SAFETY: `ptrs[0]` maps `[0, 1 MiB)` and no vCPU is running yet.
    unsafe { guest::write_bytes(ptrs[0], usize::try_from(ENTRY.raw()).unwrap(), &code) };
    let probe_ptr = ptrs[2];

    let mut interp = Interp::new(lab.create_vcpu(VcpuId::new(0), ENTRY));
    let mut seq = 1_u32;
    let mut next_val = || {
        let v = 0xa500_0000 | seq;
        seq += 1;
        v
    };

    let t0 = Instant::now();
    let v = next_val();
    interp.sweep(SWEEP_START, SWEEP_END, GUEST_PAGE, v);
    let t_cold = t0.elapsed();

    let mut warm_durs = Vec::with_capacity(WARM_SWEEPS);
    for _ in 0..WARM_SWEEPS {
        let t = Instant::now();
        let v = next_val();
        interp.sweep(SWEEP_START, SWEEP_END, GUEST_PAGE, v);
        warm_durs.push(t.elapsed());
    }
    let t_warm = median_duration(&mut warm_durs);

    let mut del_durs = Vec::with_capacity(ROUNDS);
    let mut after_del_durs = Vec::with_capacity(ROUNDS);
    let mut set_durs = Vec::with_capacity(ROUNDS);
    let mut after_set_durs = Vec::with_capacity(ROUNDS);
    let mut last_val = 0_u32;

    for _ in 0..ROUNDS {
        let t = Instant::now();
        lab.vm().delete_memslot(PROBE_SLOT).unwrap();
        del_durs.push(t.elapsed());

        let t = Instant::now();
        let v = next_val();
        interp.sweep(SWEEP_START, SWEEP_END, GUEST_PAGE, v);
        after_del_durs.push(t.elapsed());

        let t = Instant::now();
        // SAFETY: `probe_ptr` remains mapped inside `lab` for `probe_range.len()` until `vm` drops.
        unsafe {
            lab.vm()
                .set_memslot(PROBE_SLOT, probe_range, probe_ptr, MemslotFlags::default())
        }
        .unwrap();
        set_durs.push(t.elapsed());

        let t = Instant::now();
        last_val = next_val();
        interp.sweep(SWEEP_START, SWEEP_END, GUEST_PAGE, last_val);
        after_set_durs.push(t.elapsed());
    }

    assert_eq!(interp.read(SWEEP_START), last_val);
    assert_eq!(
        interp.read((SWEEP_END.raw() - u64::from(GUEST_PAGE)).into()),
        last_val
    );
    assert_eq!(interp.mmio_exits(), 0);

    let t_del = median_duration(&mut del_durs);
    let t_after_del = median_duration(&mut after_del_durs);
    let t_set = median_duration(&mut set_durs);
    let t_after_set = median_duration(&mut after_set_durs);

    eprintln!(
        "[S8a] config={} t_cold_ms={:.2} t_warm_ms={:.2} \
         t_del_us={:.1} t_after_del_ms={:.2} t_set_us={:.1} t_after_set_ms={:.2}",
        config.label(),
        t_cold.as_secs_f64() * 1e3,
        t_warm.as_secs_f64() * 1e3,
        t_del.as_secs_f64() * 1e6,
        t_after_del.as_secs_f64() * 1e3,
        t_set.as_secs_f64() * 1e6,
        t_after_set.as_secs_f64() * 1e3,
    );
}

#[test]
fn s8_slot_zap_all_refault_cost() {
    run_s8a(QuirkConfig::Default);
    run_s8a(QuirkConfig::SlotZapAllDisabled);
}

#[test]
fn s8_memslot_update_latency_vs_slot_count() {
    const SLOT_LEN: usize = 2 * MIB;
    const BASE_GPA: u64 = 0x4000_0000;
    const COUNTS: &[usize] = &[1, 32, 128, 509];
    const ITERS: usize = 50;

    let ctx = KvmContext::from_dev_path("/dev/kvm").unwrap();
    let nr_memslots = ctx.fd.check_extension_int(Cap::NrMemslots);
    eprintln!("[S8b] KVM_CAP_NR_MEMSLOTS={nr_memslots}");
    assert!(
        nr_memslots > 509,
        "host KVM_CAP_NR_MEMSLOTS ({nr_memslots}) must exceed 509 for scaling probe"
    );

    for config in [QuirkConfig::Default, QuirkConfig::SlotZapAllDisabled] {
        for &n in COUNTS {
            // Declare backing and reservation before `vm` so `vm` drops first.
            let memfd = SealedMemfd::new("memlab-s8b", SLOT_LEN as u64);
            let mut reservation = Reservation::new(SLOT_LEN);
            let host_ptr = reservation.map_shared(0, &memfd, 0, SLOT_LEN);

            let vm = KvmVm::create(&ctx).unwrap();
            if matches!(config, QuirkConfig::SlotZapAllDisabled) {
                vm.disable_slot_zap_all().unwrap();
            }

            for i in 0..n {
                let slot = MemslotId::new(u16::try_from(i).unwrap());
                let gpa = GpaRange::from_start_len(
                    Gpa::new(BASE_GPA + (i as u64) * (SLOT_LEN as u64)),
                    SLOT_LEN as u64,
                )
                .unwrap();
                // SAFETY: `host_ptr` stays mapped in `reservation` until after `vm` is dropped;
                // KVM allows distinct non-overlapping GPA slots to alias the same HVA.
                unsafe { vm.set_memslot(slot, gpa, host_ptr, MemslotFlags::default()) }.unwrap();
            }

            let probe_slot = MemslotId::new(u16::try_from(n).unwrap());
            let probe_gpa = GpaRange::from_start_len(
                Gpa::new(BASE_GPA + (n as u64) * (SLOT_LEN as u64)),
                SLOT_LEN as u64,
            )
            .unwrap();

            let mut set_durs = Vec::with_capacity(ITERS);
            let mut del_durs = Vec::with_capacity(ITERS);
            for _ in 0..ITERS {
                let t0 = Instant::now();
                // SAFETY: `host_ptr` remains mapped until after `vm` is dropped.
                unsafe { vm.set_memslot(probe_slot, probe_gpa, host_ptr, MemslotFlags::default()) }
                    .unwrap();
                set_durs.push(t0.elapsed());

                let t1 = Instant::now();
                vm.delete_memslot(probe_slot).unwrap();
                del_durs.push(t1.elapsed());
            }

            let (set_med, set_max) = median_and_max_us(&mut set_durs);
            let (del_med, del_max) = median_and_max_us(&mut del_durs);
            eprintln!(
                "[S8b] config={} n={} set_us(med={:.1}, max={:.1}) delete_us(med={:.1}, max={:.1})",
                config.label(),
                n,
                set_med,
                set_max,
                del_med,
                del_max,
            );

            // Drop `vm` explicitly before `reservation` unmaps `host_ptr`.
            drop(vm);
        }
    }
}
