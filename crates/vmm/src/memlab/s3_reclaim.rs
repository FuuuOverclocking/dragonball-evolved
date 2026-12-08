//! Scenario S3: discard reclamation barrier experiments.
//!
//! All sub-scenarios keep the virtual address reservation alive for the whole test (eliminating
//! use-after-unmap by construction) so that discard barrier ordering and overhead are measured
//! in isolation:
//! - S3a: TOCTOU window where short readers with a stale view write into a punched block.
//! - S3b: Long-lived offline readers holding in-flight operations without vs with leases.
//! - S3c: Reader hot-path overhead and writer barrier latency (`Static`, `ArcSwap`, `Arc`, `Qsbr`).
//! - S3d: Offline blocked reader (does not stall QSBR) vs stuck-in-CS reader (watchdog catches it).

use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;

use crate::memlab::backing::{PAGE_SIZE, Reservation, SealedMemfd};
use crate::memlab::qsbr::Qsbr;

const BLOCK_PAGES: usize = 16;
const BLOCK_LEN: usize = BLOCK_PAGES * PAGE_SIZE;

#[derive(Clone, Copy)]
struct View {
    plugged: bool,
}

/// Control-thread owner for every heap-allocated `View` published via an `AtomicPtr<View>`.
///
/// Declared outside `std::thread::scope` so all reader threads join before any pointer is freed.
struct ViewHistory(Vec<*mut View>);

impl ViewHistory {
    fn new(initial: View) -> (Self, AtomicPtr<View>) {
        let ptr = Box::into_raw(Box::new(initial));
        (Self(vec![ptr]), AtomicPtr::new(ptr))
    }

    fn publish(&mut self, cell: &AtomicPtr<View>, view: View) {
        let ptr = Box::into_raw(Box::new(view));
        self.0.push(ptr);
        cell.store(ptr, Ordering::SeqCst);
    }
}

impl Drop for ViewHistory {
    fn drop(&mut self) {
        for ptr in self.0.drain(..) {
            // SAFETY: Each pointer came from `Box::into_raw` and all reader threads using the
            // corresponding `AtomicPtr` have joined before `ViewHistory` is dropped.
            unsafe { drop(Box::from_raw(ptr)) };
        }
    }
}

fn load_view(cell: &AtomicPtr<View>) -> View {
    let ptr = cell.load(Ordering::SeqCst);
    // SAFETY: Every pointer stored into `cell` was allocated by `ViewHistory`, is immutable after
    // publication, and remains valid until after `std::thread::scope` joins all readers.
    unsafe { *ptr }
}

/// Shared handle to a `BLOCK_LEN`-byte mapped region whose `Reservation` outlives the thread scope.
#[derive(Clone, Copy)]
struct SharedBlock {
    ptr: *mut u8,
}

// SAFETY: `SharedBlock` only aliases the mapped guest-memory simulation range whose `Reservation`
// stays mapped until after `std::thread::scope` joins; all accesses are volatile `u64` stores.
unsafe impl Send for SharedBlock {}
// SAFETY: Concurrent volatile writes to guest-memory backing pages mirror concurrent DMA/vCPU
// accesses on shared memory and do not form Rust references.
unsafe impl Sync for SharedBlock {}

impl SharedBlock {
    fn new(base: NonNull<u8>) -> Self {
        Self { ptr: base.as_ptr() }
    }

    fn write_page(self, page: usize, val: u64) {
        let offset = (page % BLOCK_PAGES) * PAGE_SIZE;
        // SAFETY: `offset + 8 <= BLOCK_LEN` and `PAGE_SIZE` is a multiple of `align_of::<u64>()`.
        unsafe {
            self.ptr.add(offset).cast::<u64>().write_volatile(val);
        }
    }
}

/// Cache-line padded per-worker scratch word for S3c (avoids false sharing between workers).
#[repr(align(128))]
struct PaddedScratch {
    word: u64,
}

fn wait_grace(qsbr: &Qsbr, target: u64, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        match qsbr.poll(target) {
            Ok(()) => return,
            Err(lagging) => {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for QSBR grace period target={target}; lagging={lagging:?}"
                );
                thread::yield_now();
            }
        }
    }
}

fn wait_lease_zero(lease: &AtomicU32, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while lease.load(Ordering::SeqCst) != 0 {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for long-lived lease count to drain"
        );
        thread::yield_now();
    }
}

fn spin_ns(ns: u64) {
    if ns == 0 {
        return;
    }
    let start = Instant::now();
    let dur = Duration::from_nanos(ns);
    while start.elapsed() < dur {
        std::hint::spin_loop();
    }
}

fn median_f64(values: &mut [f64]) -> f64 {
    assert!(!values.is_empty());
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    if values.len().is_multiple_of(2) {
        (values[mid - 1] + values[mid]) * 0.5
    } else {
        values[mid]
    }
}

fn median_and_p99_us(samples: &mut [Duration]) -> (f64, f64) {
    assert!(!samples.is_empty());
    samples.sort_unstable();
    let mid = samples.len() / 2;
    let med = if samples.len().is_multiple_of(2) {
        (samples[mid - 1].as_secs_f64() + samples[mid].as_secs_f64()) * 0.5e6
    } else {
        samples[mid].as_secs_f64() * 1e6
    };
    let p99_idx = ((samples.len() * 99) / 100).min(samples.len() - 1);
    let p99 = samples[p99_idx].as_secs_f64() * 1e6;
    (med, p99)
}

#[derive(Clone, Copy)]
enum S3aVariant {
    NoBarrier,
    Qsbr,
}

impl S3aVariant {
    fn label(self) -> &'static str {
        match self {
            Self::NoBarrier => "no_barrier",
            Self::Qsbr => "qsbr",
        }
    }
}

fn run_s3a(variant: S3aVariant, delay_ns: u64) {
    const WORKERS: usize = 4;
    const ROUNDS: usize = 500;
    const TIMEOUT: Duration = Duration::from_secs(1);

    let memfd = SealedMemfd::new("memlab-s3a", BLOCK_LEN as u64);
    let mut reservation = Reservation::new(BLOCK_LEN);
    let block = SharedBlock::new(reservation.map_shared(0, &memfd, 0, BLOCK_LEN));

    let qsbr = Qsbr::new(WORKERS);
    let (mut history, cell) = ViewHistory::new(View { plugged: false });
    let stop = AtomicBool::new(false);
    let ready = Barrier::new(WORKERS + 1);

    let repop_rounds = thread::scope(|s| {
        for worker_id in 0..WORKERS {
            let qsbr = &qsbr;
            let cell = &cell;
            let stop = &stop;
            let ready = &ready;
            s.spawn(move || {
                let reader = qsbr.register();
                reader.online();
                ready.wait();

                let mut page = worker_id % BLOCK_PAGES;
                let mut seq = 1_u64;
                while !stop.load(Ordering::Acquire) {
                    let view = load_view(cell);
                    if view.plugged {
                        spin_ns(delay_ns);
                        block.write_page(page, seq);
                        page = (page + 1) % BLOCK_PAGES;
                        seq = seq.wrapping_add(1);
                    }
                    reader.quiescent();
                }
                reader.offline();
            });
        }

        ready.wait();
        let mut repop = 0_usize;
        for _ in 0..ROUNDS {
            history.publish(&cell, View { plugged: true });
            thread::sleep(Duration::from_micros(50));

            history.publish(&cell, View { plugged: false });
            let t = qsbr.advance();
            if matches!(variant, S3aVariant::Qsbr) {
                wait_grace(&qsbr, t, TIMEOUT);
            }

            memfd.punch_hole(0, BLOCK_LEN as u64);

            // Drain any in-flight writes before observing whether the punched hole was repopulated.
            let t2 = qsbr.advance();
            wait_grace(&qsbr, t2, TIMEOUT);
            if memfd.allocated_bytes() > 0 {
                repop += 1;
            }
        }

        stop.store(true, Ordering::Release);
        repop
    });

    eprintln!(
        "[S3a] variant={} delay_ns={delay_ns} rounds={ROUNDS} repop_rounds={repop_rounds}",
        variant.label()
    );
    if matches!(variant, S3aVariant::Qsbr) {
        assert_eq!(
            repop_rounds, 0,
            "QSBR barrier must prevent stale-view writes from repopulating punched pages"
        );
    }
}

#[test]
fn s3_discard_window_short_readers() {
    for variant in [S3aVariant::NoBarrier, S3aVariant::Qsbr] {
        for delay_ns in [0, 2_000] {
            run_s3a(variant, delay_ns);
        }
    }
}

#[derive(Clone, Copy)]
enum S3bVariant {
    QsbrOnly,
    QsbrLease,
}

impl S3bVariant {
    fn label(self) -> &'static str {
        match self {
            Self::QsbrOnly => "qsbr_only",
            Self::QsbrLease => "qsbr_lease",
        }
    }
}

fn run_s3b(variant: S3bVariant) {
    const SHORT_WORKERS: usize = 2;
    const ROUNDS: usize = 200;
    const TIMEOUT: Duration = Duration::from_secs(1);

    let memfd = SealedMemfd::new("memlab-s3b", BLOCK_LEN as u64);
    let mut reservation = Reservation::new(BLOCK_LEN);
    let block = SharedBlock::new(reservation.map_shared(0, &memfd, 0, BLOCK_LEN));

    let qsbr = Qsbr::new(SHORT_WORKERS + 1);
    let (mut history, cell) = ViewHistory::new(View { plugged: false });
    let lease = AtomicU32::new(0);
    let stop = AtomicBool::new(false);
    let ready = Barrier::new(SHORT_WORKERS + 2);

    let repop_rounds = thread::scope(|s| {
        // Long-lived I/O worker: acquires a lease inside a short critical section, then goes
        // offline while the simulated async I/O sleeps and writes.
        {
            let qsbr = &qsbr;
            let cell = &cell;
            let lease = &lease;
            let stop = &stop;
            let ready = &ready;
            s.spawn(move || {
                let reader = qsbr.register();
                ready.wait();

                let mut page = 0_usize;
                let mut seq = 1_u64;
                while !stop.load(Ordering::Acquire) {
                    reader.online();
                    let view = load_view(cell);
                    let leased = if view.plugged {
                        lease.fetch_add(1, Ordering::SeqCst);
                        true
                    } else {
                        false
                    };
                    reader.quiescent();
                    reader.offline();

                    if leased {
                        thread::sleep(Duration::from_micros(100));
                        block.write_page(page, seq);
                        page = (page + 1) % BLOCK_PAGES;
                        seq = seq.wrapping_add(1);
                        lease.fetch_sub(1, Ordering::SeqCst);
                    } else {
                        thread::yield_now();
                    }
                }
            });
        }

        // Short-reader workers (delay_ns = 0).
        for worker_id in 0..SHORT_WORKERS {
            let qsbr = &qsbr;
            let cell = &cell;
            let stop = &stop;
            let ready = &ready;
            s.spawn(move || {
                let reader = qsbr.register();
                reader.online();
                ready.wait();

                let mut page = (worker_id + 1) % BLOCK_PAGES;
                let mut seq = 1_u64;
                while !stop.load(Ordering::Acquire) {
                    let view = load_view(cell);
                    if view.plugged {
                        block.write_page(page, seq);
                        page = (page + 1) % BLOCK_PAGES;
                        seq = seq.wrapping_add(1);
                    }
                    reader.quiescent();
                }
                reader.offline();
            });
        }

        ready.wait();
        let mut repop = 0_usize;
        for _ in 0..ROUNDS {
            history.publish(&cell, View { plugged: true });
            thread::sleep(Duration::from_micros(300));

            history.publish(&cell, View { plugged: false });
            let t = qsbr.advance();
            wait_grace(&qsbr, t, TIMEOUT);
            if matches!(variant, S3bVariant::QsbrLease) {
                wait_lease_zero(&lease, TIMEOUT);
            }

            memfd.punch_hole(0, BLOCK_LEN as u64);

            // Drain all in-flight I/O and short writes before observing `allocated_bytes`.
            wait_lease_zero(&lease, TIMEOUT);
            let t2 = qsbr.advance();
            wait_grace(&qsbr, t2, TIMEOUT);
            if memfd.allocated_bytes() > 0 {
                repop += 1;
            }
        }

        stop.store(true, Ordering::Release);
        repop
    });

    eprintln!(
        "[S3b] variant={} rounds={ROUNDS} repop_rounds={repop_rounds}",
        variant.label()
    );
    if matches!(variant, S3bVariant::QsbrLease) {
        assert_eq!(
            repop_rounds, 0,
            "QSBR + lease barrier must prevent in-flight I/O from repopulating punched pages"
        );
    }
}

#[test]
fn s3_discard_window_long_lived() {
    run_s3b(S3bVariant::QsbrOnly);
    run_s3b(S3bVariant::QsbrLease);
}

#[derive(Clone, Copy)]
enum S3cVariant {
    Static,
    ArcSwapLoad,
    ArcClone,
    Qsbr,
}

impl S3cVariant {
    fn label(self) -> &'static str {
        match self {
            Self::Static => "static",
            Self::ArcSwapLoad => "arc_swap_load",
            Self::ArcClone => "arc_clone",
            Self::Qsbr => "qsbr",
        }
    }
}

fn run_s3c(variant: S3cVariant, workers: usize) {
    const WINDOW: Duration = Duration::from_millis(200);
    const PUBLISH_INTERVAL: Duration = Duration::from_millis(1);
    const TIMEOUT: Duration = Duration::from_secs(1);

    let static_view = View { plugged: true };
    let arc_swap = ArcSwap::from_pointee(View { plugged: true });
    let qsbr = Qsbr::new(workers);
    let (mut history, cell) = ViewHistory::new(View { plugged: true });

    let stop = AtomicBool::new(false);
    let ready = Barrier::new(workers + 1);

    let (mut reader_ns, mut writer_waits) = thread::scope(|s| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let static_view = &static_view;
            let arc_swap = &arc_swap;
            let qsbr = &qsbr;
            let cell = &cell;
            let stop = &stop;
            let ready = &ready;
            handles.push(s.spawn(move || {
                let mut scratch = PaddedScratch { word: 0 };
                let scratch_ptr: *mut u64 = &raw mut scratch.word;
                let reader = matches!(variant, S3cVariant::Qsbr).then(|| {
                    let r = qsbr.register();
                    r.online();
                    r
                });

                ready.wait();
                let start = Instant::now();
                let mut iters = 0_u64;
                while !stop.load(Ordering::Relaxed) {
                    match variant {
                        S3cVariant::Static => {
                            if static_view.plugged {
                                // SAFETY: `scratch_ptr` points to this thread's own `PaddedScratch`.
                                unsafe { scratch_ptr.write_volatile(iters) };
                            }
                        }
                        S3cVariant::ArcSwapLoad => {
                            let guard = arc_swap.load();
                            if guard.plugged {
                                // SAFETY: `scratch_ptr` points to this thread's own `PaddedScratch`.
                                unsafe { scratch_ptr.write_volatile(iters) };
                            }
                        }
                        S3cVariant::ArcClone => {
                            let view = arc_swap.load_full();
                            if view.plugged {
                                // SAFETY: `scratch_ptr` points to this thread's own `PaddedScratch`.
                                unsafe { scratch_ptr.write_volatile(iters) };
                            }
                        }
                        S3cVariant::Qsbr => {
                            let view = load_view(cell);
                            if view.plugged {
                                // SAFETY: `scratch_ptr` points to this thread's own `PaddedScratch`.
                                unsafe { scratch_ptr.write_volatile(iters) };
                            }
                            reader.as_ref().unwrap().quiescent();
                        }
                    }
                    iters += 1;
                }
                let elapsed = start.elapsed();
                if let Some(r) = reader {
                    r.offline();
                }
                assert!(iters > 0, "worker completed zero iterations");
                elapsed.as_secs_f64() * 1e9 / (iters as f64)
            }));
        }

        ready.wait();
        let start = Instant::now();
        let mut waits = Vec::new();
        while start.elapsed() < WINDOW {
            thread::sleep(PUBLISH_INTERVAL);
            match variant {
                S3cVariant::Static => {}
                S3cVariant::ArcSwapLoad => {
                    arc_swap.store(Arc::new(View { plugged: true }));
                }
                S3cVariant::ArcClone => {
                    let old = arc_swap.swap(Arc::new(View { plugged: true }));
                    let t0 = Instant::now();
                    while Arc::strong_count(&old) > 1 {
                        assert!(
                            t0.elapsed() < TIMEOUT,
                            "timed out waiting for Arc strong_count to drop to 1"
                        );
                        thread::yield_now();
                    }
                    waits.push(t0.elapsed());
                }
                S3cVariant::Qsbr => {
                    history.publish(&cell, View { plugged: true });
                    let t0 = Instant::now();
                    let target = qsbr.advance();
                    wait_grace(&qsbr, target, TIMEOUT);
                    waits.push(t0.elapsed());
                }
            }
        }
        stop.store(true, Ordering::Release);

        let reader_ns: Vec<f64> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        (reader_ns, waits)
    });

    let med_ns = median_f64(&mut reader_ns);
    if writer_waits.is_empty() {
        eprintln!(
            "[S3c] variant={} workers={workers} reader_ns_per_iter={med_ns:.2} writer_wait_us=n/a",
            variant.label()
        );
    } else {
        let (med_us, p99_us) = median_and_p99_us(&mut writer_waits);
        eprintln!(
            "[S3c] variant={} workers={workers} reader_ns_per_iter={med_ns:.2} \
             writer_wait_us(med={med_us:.1},p99={p99_us:.1})",
            variant.label()
        );
    }
}

#[test]
fn s3_reader_overhead() {
    for variant in [
        S3cVariant::Static,
        S3cVariant::ArcSwapLoad,
        S3cVariant::ArcClone,
        S3cVariant::Qsbr,
    ] {
        for workers in [1, 4, 16] {
            run_s3c(variant, workers);
        }
    }
}

#[test]
fn s3_stuck_reader() {
    const SLEEP_MS: u64 = 200;
    const WATCHDOG: Duration = Duration::from_millis(50);
    const TIMEOUT: Duration = Duration::from_secs(2);

    // Case A: an offline blocked reader must not delay the grace period.
    {
        let qsbr = Qsbr::new(2);
        let ready = Barrier::new(2);

        thread::scope(|s| {
            let qsbr_ref = &qsbr;
            let ready_ref = &ready;
            s.spawn(move || {
                let r = qsbr_ref.register();
                r.online();
                r.offline();
                ready_ref.wait();
                thread::sleep(Duration::from_millis(SLEEP_MS));
            });

            ready.wait();
            let t0 = Instant::now();
            let target = qsbr.advance();
            wait_grace(&qsbr, target, TIMEOUT);
            let elapsed = t0.elapsed();
            eprintln!(
                "[S3d] case=offline_blocked grace_ms={:.3} lagging=[]",
                elapsed.as_secs_f64() * 1e3
            );
            assert!(
                elapsed < WATCHDOG,
                "offline reader stalled grace period ({elapsed:?} >= {WATCHDOG:?})"
            );
        });
    }

    // Case B: a reader stuck inside an online critical section stalls the grace period and is
    // identified by slot index when the watchdog expires.
    {
        let qsbr = Qsbr::new(2);
        let ready = Barrier::new(2);
        let reader_idx = AtomicUsize::new(usize::MAX);

        thread::scope(|s| {
            let qsbr_ref = &qsbr;
            let ready_ref = &ready;
            let reader_idx_ref = &reader_idx;
            s.spawn(move || {
                let r = qsbr_ref.register();
                reader_idx_ref.store(r.index(), Ordering::Release);
                r.online();
                ready_ref.wait();
                thread::sleep(Duration::from_millis(SLEEP_MS));
                r.quiescent();
                r.offline();
            });

            ready.wait();
            let stuck_idx = reader_idx.load(Ordering::Acquire);
            let t0 = Instant::now();
            let target = qsbr.advance();

            while t0.elapsed() < WATCHDOG {
                if qsbr.poll(target).is_ok() {
                    panic!("grace period completed before stuck reader exited critical section");
                }
                thread::sleep(Duration::from_millis(1));
            }

            let lagging = qsbr
                .poll(target)
                .expect_err("watchdog expected lagging reader at 50 ms deadline");
            assert!(
                lagging.contains(&stuck_idx),
                "watchdog lagging list {lagging:?} did not identify stuck reader {stuck_idx}"
            );

            wait_grace(&qsbr, target, TIMEOUT);
            let elapsed = t0.elapsed();
            eprintln!(
                "[S3d] case=stuck_in_cs grace_ms={:.2} lagging={lagging:?}",
                elapsed.as_secs_f64() * 1e3
            );
        });
    }
}
