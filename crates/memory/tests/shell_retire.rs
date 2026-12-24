//! End-to-end multi-threaded retirement stress test exercising the production `memory` shell
//! (`HostMemory`, `QsbrDomain`, `ViewCell`, `ViewGuard`, `GuestWriteLease`, `DirtyBitmap`,
//! `observe_leases_drained`) driven by the pure `retire::{begin, step}` state machine.

#![allow(clippy::disallowed_methods)]

use core::num::NonZeroU64;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use memory::{
    AccessError, Action, BackingKind, BackingSpec, DirtyBitmap, Fact, GracePeriodPassed,
    GraceTicket, HostMemory, LeaseCounterRef, LeaseTable, MemoryAccess, MemoryMap, OnViolation,
    QsbrDomain, RegionKind, RegionRecord, RetireError, RetireRequest, RetireState, RetireTarget,
    ViewCell, ViewSnapshot, VirtioMemViewInput,
};
use primitive::{BackingId, Gpa, GpaRange, Pow2, RegionId};

const MIB: u64 = 1 << 20;
const GPA_LIMIT: u64 = 64 * MIB;
const VMEM_BASE: u64 = 8 * MIB;
const BLOCK_SIZE: u64 = 2 * MIB;
const VMEM_LEN: u64 = 4 * MIB; // 2 blocks: block 0 [8 MiB, 10 MiB), block 1 [10 MiB, 12 MiB)

fn poll_grace(domain: &QsbrDomain, ticket: &GraceTicket, timeout: Duration) -> GracePeriodPassed {
    let deadline = Instant::now() + timeout;
    loop {
        match domain.poll(ticket) {
            Ok(proof) => return proof,
            Err(lagging) => {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for QSBR grace period target={}; lagging={lagging:?}",
                    ticket.target()
                );
                thread::yield_now();
            }
        }
    }
}

fn wait_leases_drained(proof: &GracePeriodPassed, counters: &[LeaseCounterRef], timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while memory::observe_leases_drained(proof, counters).is_none() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for leases to drain"
        );
        thread::yield_now();
    }
}

fn setup_vmem() -> (
    MemoryMap,
    HostMemory,
    BackingId,
    RegionId,
    Pow2,
    BTreeMap<RegionId, Arc<DirtyBitmap>>,
) {
    let page = memory::host_page_size();
    let backing_id = BackingId::new(0);
    let region_id = RegionId::new(1);
    let block_size = Pow2::new(BLOCK_SIZE).unwrap();
    let range = GpaRange::from_start_len(VMEM_BASE.into(), VMEM_LEN).unwrap();

    let map = MemoryMap::new()
        .add_backing(
            backing_id,
            BackingSpec {
                size: VMEM_LEN,
                page_size: page,
                kind: BackingKind::SealedMemfd,
            },
        )
        .unwrap()
        .add_region(
            range,
            RegionRecord {
                id: region_id,
                kind: RegionKind::VirtioMem {
                    slot_size: NonZeroU64::new(BLOCK_SIZE).unwrap(),
                },
                backing: backing_id,
                backing_offset: 0,
                access: MemoryAccess::ReadWrite,
            },
        )
        .unwrap();

    let mut host = HostMemory::new(GPA_LIMIT).unwrap();
    host.realize(&map).unwrap();

    let bm = Arc::new(DirtyBitmap::new(VMEM_LEN, page));
    bm.enable();
    let mut dirty = BTreeMap::new();
    dirty.insert(region_id, bm);

    (map, host, backing_id, region_id, block_size, dirty)
}

#[test]
fn retire_qsbr_lease_zero_reallocation() {
    const SHORT_WORKERS: usize = 2;
    const ROUNDS: usize = 200;
    const TIMEOUT: Duration = Duration::from_secs(2);

    let (map, host, backing_id, region_id, block_size, dirty) = setup_vmem();
    let page = memory::host_page_size().get();
    let block_pages = (BLOCK_SIZE / page) as usize;

    let domain = Arc::new(QsbrDomain::new(SHORT_WORKERS + 1));
    let mut leases = LeaseTable::new();
    let hidden = BTreeSet::new();

    let init_snap = ViewSnapshot::build(
        0,
        &map,
        &host,
        &[VirtioMemViewInput {
            region: region_id,
            block_size,
            plugged: &[false, false],
        }],
        &hidden,
        &mut leases,
        &dirty,
    )
    .unwrap();
    let block0_counter = leases.get(region_id, Some(0)).unwrap();
    let cell = ViewCell::new(Box::new(init_snap));

    let stop = AtomicBool::new(false);
    let short_writes = AtomicU64::new(0);
    let long_writes = AtomicU64::new(0);
    let ready = Barrier::new(SHORT_WORKERS + 2);

    let repop_rounds = thread::scope(|s| {
        // Long-lived I/O worker: acquires a `GuestWriteLease` inside a short QSBR critical
        // section, goes offline, sleeps 100 us to simulate async I/O, writes 4 bytes, and commits
        // via `finish(4)` (marking dirty before dropping the lease token).
        {
            let domain = Arc::clone(&domain);
            let cell = &cell;
            let stop = &stop;
            let ready = &ready;
            let long_writes = &long_writes;
            s.spawn(move || {
                let mut offline = domain.register().unwrap();
                ready.wait();

                let mut page_idx = 0_usize;
                let mut seq = 1_u32;
                while !stop.load(Ordering::Acquire) {
                    let mut online = offline.online();
                    let gpa = Gpa::new(VMEM_BASE + (page_idx as u64) * page);
                    let lease_opt = {
                        let guard = online.view(cell);
                        match guard.lease_write(&[(gpa, 4)]) {
                            Ok(lease) => Some(lease),
                            Err(AccessError::Unplugged { .. }) => None,
                            Err(other) => panic!("unexpected access error in long worker: {other}"),
                        }
                    };
                    online.quiescent();
                    offline = online.offline();

                    if let Some(lease) = lease_opt {
                        thread::sleep(Duration::from_micros(100));
                        let seg = lease.segments()[0];
                        assert_eq!(seg.len, 4);
                        // SAFETY: `lease` holds a live `LeaseToken` on block 0 and `HostMemory`
                        // outlives `thread::scope`, so `seg.ptr` points to 4 writable bytes.
                        unsafe {
                            seg.ptr.as_ptr().cast::<u32>().write_volatile(seq);
                        }
                        lease.finish(4);
                        page_idx = (page_idx + 1) % block_pages;
                        seq = seq.wrapping_add(1);
                        long_writes.fetch_add(1, Ordering::Relaxed);
                    } else {
                        thread::yield_now();
                    }
                }
            });
        }

        // Short-reader workers: perform short volatile writes through `ViewGuard::write` and
        // report `quiescent()` at every loop boundary.
        for worker_id in 0..SHORT_WORKERS {
            let domain = Arc::clone(&domain);
            let cell = &cell;
            let stop = &stop;
            let ready = &ready;
            let short_writes = &short_writes;
            s.spawn(move || {
                let mut online = domain.register().unwrap().online();
                ready.wait();

                let mut page_idx = (worker_id + 1) % block_pages;
                let mut seq = 1_u32;
                while !stop.load(Ordering::Acquire) {
                    let gpa = Gpa::new(VMEM_BASE + (page_idx as u64) * page);
                    {
                        let guard = online.view(cell);
                        match guard.write(gpa, &seq.to_le_bytes()) {
                            Ok(()) => {
                                page_idx = (page_idx + 1) % block_pages;
                                seq = seq.wrapping_add(1);
                                short_writes.fetch_add(1, Ordering::Relaxed);
                            }
                            Err(AccessError::Unplugged { .. }) => {}
                            Err(other) => {
                                panic!("unexpected access error in short worker: {other}");
                            }
                        }
                    }
                    online.quiescent();
                }
                let _offline = online.offline();
            });
        }

        ready.wait();
        let mut version = 1_u64;
        let mut repop = 0_usize;

        for _ in 0..ROUNDS {
            // Plug block 0 and let readers exercise it.
            let plugged_snap = ViewSnapshot::build(
                version,
                &map,
                &host,
                &[VirtioMemViewInput {
                    region: region_id,
                    block_size,
                    plugged: &[true, false],
                }],
                &hidden,
                &mut leases,
                &dirty,
            )
            .unwrap();
            version += 1;
            let retired_prev = cell.publish(&domain, Box::new(plugged_snap));
            thread::sleep(Duration::from_micros(300));

            // Drive the pure retire state machine for block 0.
            let target = RetireTarget::VirtioMemBlocks {
                region: region_id,
                first_block: 0,
                count: 1,
            };
            let (state, begin_actions) = memory::begin(RetireRequest {
                target,
                projections: BTreeSet::new(),
                on_violation: OnViolation::Trap,
            });
            assert_eq!(
                begin_actions,
                vec![Action::PublishWithout(target), Action::StartGracePeriod]
            );

            // Action::PublishWithout
            let unplugged_snap = ViewSnapshot::build(
                version,
                &map,
                &host,
                &[VirtioMemViewInput {
                    region: region_id,
                    block_size,
                    plugged: &[false, false],
                }],
                &hidden,
                &mut leases,
                &dirty,
            )
            .unwrap();
            version += 1;
            let retired_plugged = cell.publish(&domain, Box::new(unplugged_snap));

            // Action::StartGracePeriod -> Fact::GracePeriodPassed
            let ticket = domain.start_grace();
            let proof = poll_grace(&domain, &ticket, TIMEOUT);

            // Reclaim both retired snapshots using the post-publish grace proof.
            retired_prev.free(&proof).unwrap();
            retired_plugged.free(&proof).unwrap();

            let (state, actions) = memory::step(state, Fact::GracePeriodPassed).unwrap();
            assert_eq!(actions, vec![Action::PollLeases]);

            // Action::PollLeases -> Fact::LeasesDrained (ordered strictly after GracePeriodPassed)
            wait_leases_drained(&proof, std::slice::from_ref(&block0_counter), TIMEOUT);
            let (state, actions) = memory::step(state, Fact::LeasesDrained).unwrap();
            assert_eq!(actions, vec![Action::CommitDiscard(target)]);

            // Action::CommitDiscard -> Fact::Discarded
            host.punch_hole(backing_id, 0, BLOCK_SIZE).unwrap();
            let (state, actions) = memory::step(state, Fact::Discarded).unwrap();
            assert_eq!(state, RetireState::Completed { target });
            assert_eq!(actions, vec![Action::ReplyCompleted]);

            // Extra barrier before observing `allocated_bytes` so any stray late write would be
            // guaranteed visible.
            let verify_ticket = domain.start_grace();
            let verify_proof = poll_grace(&domain, &verify_ticket, TIMEOUT);
            wait_leases_drained(
                &verify_proof,
                std::slice::from_ref(&block0_counter),
                TIMEOUT,
            );

            let alloc = host.backing(backing_id).unwrap().allocated_bytes().unwrap();
            if alloc > 0 {
                repop += 1;
            }
        }

        stop.store(true, Ordering::Release);
        repop
    });

    assert!(
        short_writes.load(Ordering::Relaxed) > 0,
        "short readers never observed plugged block"
    );
    assert!(
        long_writes.load(Ordering::Relaxed) > 0,
        "long reader never acquired a write lease"
    );
    assert!(
        dirty
            .get(&region_id)
            .unwrap()
            .take()
            .into_iter()
            .any(|w| w != 0),
        "expected dirty bitmap to record writes"
    );
    assert_eq!(
        repop_rounds, 0,
        "production QSBR + ordered lease barrier must prevent any repopulation after punch_hole"
    );
}

#[test]
#[ignore = "demonstrates the SplitEarly counterexample prevented by observe_leases_drained(&GracePeriodPassed, ...)"]
fn split_early_counterexample_demo() {
    let (map, host, backing_id, region_id, block_size, dirty) = setup_vmem();
    let domain = Arc::new(QsbrDomain::new(1));
    let mut leases = LeaseTable::new();
    let hidden = BTreeSet::new();

    let plugged_snap = ViewSnapshot::build(
        1,
        &map,
        &host,
        &[VirtioMemViewInput {
            region: region_id,
            block_size,
            plugged: &[true, false],
        }],
        &hidden,
        &mut leases,
        &dirty,
    )
    .unwrap();
    let block0_counter = leases.get(region_id, Some(0)).unwrap();
    let cell = ViewCell::new(Box::new(plugged_snap));

    // Step 1: Pure state machine rejects observing LeasesDrained before GracePeriodPassed.
    let target = RetireTarget::VirtioMemBlocks {
        region: region_id,
        first_block: 0,
        count: 1,
    };
    let (state, _) = memory::begin(RetireRequest {
        target,
        projections: BTreeSet::new(),
        on_violation: OnViolation::Trap,
    });
    assert_eq!(
        memory::step(state, Fact::LeasesDrained),
        Err(RetireError::LeasesBeforeGrace)
    );

    // Step 2: Deterministic interleaving showing what goes wrong if a buggy caller bypasses
    // `observe_leases_drained(&GracePeriodPassed, ...)` and peeks `counter.count() == 0` early.
    let reader_pinned_stale = Barrier::new(2);
    let writer_peeked_zero = Barrier::new(2);
    let writer_punched_hole = Barrier::new(2);

    thread::scope(|s| {
        let domain_r = Arc::clone(&domain);
        let cell_r = &cell;
        let b1 = &reader_pinned_stale;
        let b2 = &writer_peeked_zero;
        let b3 = &writer_punched_hole;

        s.spawn(move || {
            let mut online = domain_r.register().unwrap().online();
            let lease = {
                // Reader enters CS and pins stale snapshot v1 (block 0 plugged).
                let guard = online.view(cell_r);
                b1.wait();
                // Wait until buggy writer publishes v2 AND observes `counter.count() == 0` early.
                b2.wait();
                // Still on stale snapshot v1: reader legally acquires a brand-new lease!
                guard.lease_write(&[(VMEM_BASE.into(), 4)]).unwrap()
            };
            online.quiescent();
            let _offline = online.offline();

            // Wait until buggy writer finishes grace period and punches the hole.
            b3.wait();
            // Reader now performs its in-flight write under the lease acquired after early peek!
            let seg = lease.segments()[0];
            // SAFETY: `HostMemory` outlives `thread::scope` and `MAP_SHARED` `memfd` stays mapped.
            unsafe {
                seg.ptr.as_ptr().cast::<u32>().write_volatile(0xbadc_0ffe);
            }
            lease.finish(4);
        });

        // Wait for reader to pin stale v1.
        reader_pinned_stale.wait();

        // Writer publishes v2 (unplugged) and starts grace period.
        let unplugged_snap = ViewSnapshot::build(
            2,
            &map,
            &host,
            &[VirtioMemViewInput {
                region: region_id,
                block_size,
                plugged: &[false, false],
            }],
            &hidden,
            &mut leases,
            &dirty,
        )
        .unwrap();
        let retired = cell.publish(&domain, Box::new(unplugged_snap));
        let ticket = domain.start_grace();

        // BUGGY SplitEarly: peeking `count() == 0` BEFORE grace period completes sees zero!
        assert_eq!(block0_counter.count(), 0);
        writer_peeked_zero.wait();

        // Grace period completes after reader exits CS (now holding the new lease!).
        let proof = poll_grace(&domain, &ticket, Duration::from_secs(2));
        retired.free(&proof).unwrap();

        // Buggy writer trusts the stale early zero observation and punches the hole.
        host.punch_hole(backing_id, 0, BLOCK_SIZE).unwrap();
        writer_punched_hole.wait();
    });

    // The late write under the newly acquired lease repopulated the punched block!
    assert!(
        host.backing(backing_id).unwrap().allocated_bytes().unwrap() > 0,
        "SplitEarly interleaving must reproduce post-punch repopulation"
    );
}
