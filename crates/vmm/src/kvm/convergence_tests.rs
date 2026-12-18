//! Kernel ABI probes locking the `kvm_run.immediate_exit` convergence facts relied on by vCPU
//! parking loops.
//!
//! Each test uses deterministic `immediate_exit = 1` stores (or a cross-thread `VcpuKicker` for
//! blocking in-kernel `HLT`) against real `/dev/kvm` to verify:
//! - multi-fragment MMIO exits complete every remaining fragment before `KVM_RUN` returns `EINTR`,
//! - single-step MMIO and PIO reads/writes finish `complete_userspace_io` before `EINTR`,
//! - `REP INSB` into guest RAM stops on a clean iteration boundary, and
//! - kicking a vCPU blocked in in-kernel `HLT` returns `EINTR` while preserving
//!   `KVM_MP_STATE_HALTED` across repeated `KVM_RUN` entries.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Barrier, mpsc};
use std::time::{Duration, Instant};
use std::{slice, thread};

use kvm_bindings::KVM_MP_STATE_HALTED;
use primitive::{Gpa, PioPort};

use crate::kvm::kick::KickSignal;
use crate::kvm::vcpu;
use crate::kvm::vcpu::{KvmVcpu, VcpuExit};

fn set_immediate_exit(vcpu: &mut KvmVcpu) {
    let flag = vcpu.immediate_exit_ptr();
    // SAFETY: `flag` points to `kvm_run.immediate_exit` for this live `KvmVcpu`, and no other
    // thread accesses this vCPU during these single-threaded tests.
    unsafe { (*flag).store(1, Ordering::Relaxed) };
}

#[test]
fn cross_page_mmio_write_needs_second_run_before_eintr() {
    // mov eax, 0x11223344; mov [0x2ffe], eax; inc cx; jmp $
    let code = [
        0x66, 0xb8, 0x44, 0x33, 0x22, 0x11, // mov eax, 0x11223344
        0x66, 0xa3, 0xfe, 0x2f, // mov [0x2ffe], eax (crosses 0x3000 page boundary)
        0x41, // inc cx
        0xeb, 0xfe, // jmp $
    ];
    let (_vm, _page, mut vcpu) = vcpu::tests::setup_real_mode_vcpu(&code);

    let mut fragments: Vec<(Gpa, Vec<u8>)> = Vec::new();

    match vcpu.run().unwrap() {
        VcpuExit::MmioWrite { addr, data } => {
            assert_eq!(addr, 0x2ffe.into());
            fragments.push((addr, data.to_vec()));
        }
        other => panic!("expected first MmioWrite, got {other:?}"),
    }

    set_immediate_exit(&mut vcpu);

    // The second fragment must be delivered before KVM_RUN honors immediate_exit.
    match vcpu.run().unwrap() {
        VcpuExit::MmioWrite { addr, data } => {
            fragments.push((addr, data.to_vec()));
        }
        other => panic!("expected second MmioWrite before Interrupted, got {other:?}"),
    }

    match vcpu.run().unwrap() {
        VcpuExit::Interrupted => {}
        other => panic!("expected Interrupted after second MmioWrite, got {other:?}"),
    }

    assert_eq!(fragments.len(), 2);
    let (addr0, data0) = &fragments[0];
    let (addr1, data1) = &fragments[1];
    assert_eq!(addr1.raw(), addr0.raw() + data0.len() as u64);

    let mut combined = Vec::with_capacity(4);
    combined.extend_from_slice(data0);
    combined.extend_from_slice(data1);
    assert_eq!(combined, [0x44, 0x33, 0x22, 0x11]);

    let regs = vcpu.regs().unwrap();
    assert_eq!(regs.rip, 0x1000 + 10);
    assert_eq!(regs.rcx, 0);

    eprintln!(
        "cross_page_mmio_write: frag0=({:#x}, len={}), frag1=({:#x}, len={}), rip={:#x}, rcx={}",
        addr0.raw(),
        data0.len(),
        addr1.raw(),
        data1.len(),
        regs.rip,
        regs.rcx,
    );
}

#[test]
fn cross_page_mmio_read_completes_before_eintr() {
    // mov eax, [0x2ffe]; inc cx; jmp $
    let code = [
        0x66, 0xa1, 0xfe, 0x2f, // mov eax, [0x2ffe] (crosses 0x3000 page boundary)
        0x41, // inc cx
        0xeb, 0xfe, // jmp $
    ];
    let (_vm, _page, mut vcpu) = vcpu::tests::setup_real_mode_vcpu(&code);
    let pattern: [u8; 4] = [0x78, 0x56, 0x34, 0x12];

    let mut fragments: Vec<(Gpa, usize)> = Vec::new();

    match vcpu.run().unwrap() {
        VcpuExit::MmioRead { addr, data } => {
            assert_eq!(addr, 0x2ffe.into());
            let offset = (addr.raw() - 0x2ffe) as usize;
            data.copy_from_slice(&pattern[offset..offset + data.len()]);
            fragments.push((addr, data.len()));
        }
        other => panic!("expected first MmioRead, got {other:?}"),
    }

    set_immediate_exit(&mut vcpu);

    // The second fragment must be delivered before KVM_RUN honors immediate_exit.
    match vcpu.run().unwrap() {
        VcpuExit::MmioRead { addr, data } => {
            let offset = (addr.raw() - 0x2ffe) as usize;
            data.copy_from_slice(&pattern[offset..offset + data.len()]);
            fragments.push((addr, data.len()));
        }
        other => panic!("expected second MmioRead before Interrupted, got {other:?}"),
    }

    match vcpu.run().unwrap() {
        VcpuExit::Interrupted => {}
        other => panic!("expected Interrupted after second MmioRead, got {other:?}"),
    }

    assert_eq!(fragments.len(), 2);
    let (addr0, len0) = fragments[0];
    let (addr1, len1) = fragments[1];
    assert_eq!(addr1.raw(), addr0.raw() + len0 as u64);
    assert_eq!(len0 + len1, 4);

    let regs = vcpu.regs().unwrap();
    assert_eq!(
        regs.rax & 0xffff_ffff,
        u64::from(u32::from_le_bytes(pattern))
    );
    assert_eq!(regs.rip, 0x1000 + 4);
    assert_eq!(regs.rcx, 0);

    eprintln!(
        "cross_page_mmio_read: frag0=({:#x}, len={}), frag1=({:#x}, len={}), rax={:#x}, rip={:#x}, rcx={}",
        addr0.raw(),
        len0,
        addr1.raw(),
        len1,
        regs.rax,
        regs.rip,
        regs.rcx,
    );
}

#[test]
fn single_mmio_write_then_eintr() {
    // mov eax, 0x11223344; mov [0x3000], eax; inc cx; jmp $
    let code = [
        0x66, 0xb8, 0x44, 0x33, 0x22, 0x11, // mov eax, 0x11223344
        0x66, 0xa3, 0x00, 0x30, // mov [0x3000], eax (single page)
        0x41, // inc cx
        0xeb, 0xfe, // jmp $
    ];
    let (_vm, _page, mut vcpu) = vcpu::tests::setup_real_mode_vcpu(&code);

    match vcpu.run().unwrap() {
        VcpuExit::MmioWrite { addr, data } => {
            assert_eq!(addr, 0x3000.into());
            assert_eq!(data, [0x44, 0x33, 0x22, 0x11]);
        }
        other => panic!("expected MmioWrite, got {other:?}"),
    }

    set_immediate_exit(&mut vcpu);

    match vcpu.run().unwrap() {
        VcpuExit::Interrupted => {}
        other => panic!("expected Interrupted directly after single MmioWrite, got {other:?}"),
    }

    let regs = vcpu.regs().unwrap();
    assert_eq!(regs.rip, 0x1000 + 10);
    assert_eq!(regs.rcx, 0);

    eprintln!(
        "single_mmio_write: addr=0x3000, len=4, rip={:#x}, rcx={}",
        regs.rip, regs.rcx,
    );
}

#[test]
fn pio_in_completes_before_eintr() {
    // mov dx, 0x3f8; in al, dx; jmp $
    let code = [0xba, 0xf8, 0x03, 0xec, 0xeb, 0xfe];
    let (_vm, _page, mut vcpu) = vcpu::tests::setup_real_mode_vcpu(&code);

    match vcpu.run().unwrap() {
        VcpuExit::IoIn { port, data } => {
            assert_eq!(port, PioPort::new(0x3f8));
            assert_eq!(data.len(), 1);
            data[0] = 0x5a;
        }
        other => panic!("expected IoIn, got {other:?}"),
    }

    set_immediate_exit(&mut vcpu);

    match vcpu.run().unwrap() {
        VcpuExit::Interrupted => {}
        other => panic!("expected Interrupted after IoIn, got {other:?}"),
    }

    let regs = vcpu.regs().unwrap();
    assert_eq!(regs.rax & 0xff, 0x5a);
    assert_eq!(regs.rip, 0x1000 + 4);

    eprintln!("pio_in: rax={:#x}, rip={:#x}", regs.rax, regs.rip);
}

#[test]
fn rep_insb_into_ram_stops_at_iteration_boundary() {
    // rep insb; mov dx, 0x3f9; out dx, al; jmp $
    let code = [0xf3, 0x6c, 0xba, 0xf9, 0x03, 0xee, 0xeb, 0xfe];
    let (_vm, page, mut vcpu) = vcpu::tests::setup_real_mode_vcpu(&code);

    let mut sregs = vcpu.sregs().unwrap();
    sregs.es.base = 0;
    sregs.es.selector = 0;
    vcpu.set_sregs(&sregs).unwrap();

    let mut regs = vcpu.regs().unwrap();
    regs.rdi = 0x1800;
    regs.rcx = 8;
    regs.rdx = 0x3f8;
    vcpu.set_regs(&regs).unwrap();

    let mut next_byte: u8 = 0xa0;
    let mut exit_sizes: Vec<usize> = Vec::new();

    match vcpu.run().unwrap() {
        VcpuExit::IoIn { port, data } => {
            assert_eq!(port, PioPort::new(0x3f8));
            exit_sizes.push(data.len());
            for byte in data.iter_mut() {
                *byte = next_byte;
                next_byte = next_byte.wrapping_add(1);
            }
        }
        other => panic!("expected initial IoIn for rep insb, got {other:?}"),
    }

    set_immediate_exit(&mut vcpu);

    let mut extra_exits = 0usize;
    loop {
        assert!(
            extra_exits <= 16,
            "rep insb did not converge to Interrupted within 16 steps"
        );
        match vcpu.run().unwrap() {
            VcpuExit::Interrupted => break,
            VcpuExit::IoIn { port, data } => {
                assert_eq!(port, PioPort::new(0x3f8));
                extra_exits += 1;
                exit_sizes.push(data.len());
                for byte in data.iter_mut() {
                    *byte = next_byte;
                    next_byte = next_byte.wrapping_add(1);
                }
            }
            other => panic!("unexpected exit while converging rep insb: {other:?}"),
        }
    }

    let regs = vcpu.regs().unwrap();
    assert!(regs.rcx <= 8);
    let completed = (8 - regs.rcx) as usize;
    assert_eq!(regs.rdi, 0x1800 + completed as u64);
    // KVM skips RIP writeback when exhausting the string PIO read-ahead buffer, so RIP may remain
    // at 0x1000 even when RCX reaches 0 (architecturally a no-op on resume).
    if regs.rcx > 0 {
        assert_eq!(regs.rip, 0x1000);
    } else {
        assert!(
            regs.rip == 0x1000 || regs.rip == 0x1002,
            "unexpected rip after rep insb with cx=0: {:#x}",
            regs.rip
        );
    }

    // GPA 0x1800 is offset 0x800 inside the single 4 KiB page mapped at GPA 0x1000.
    // SAFETY: `page` owns a live 4 KiB mapping and the vCPU is stopped in userspace.
    let ram = unsafe { slice::from_raw_parts(page.ptr().as_ptr().add(0x800), 8) };
    for (idx, &byte) in ram[..completed].iter().enumerate() {
        assert_eq!(byte, 0xa0u8.wrapping_add(idx as u8));
    }
    assert!(ram[completed..].iter().all(|&b| b == 0));

    // Resuming after Interrupted must not re-issue completed PIO iterations; if cx == 0, `rep insb`
    // retires as a no-op and execution advances straight to the marker `out 0x3f9, al`.
    if regs.rcx == 0 {
        match vcpu.run().unwrap() {
            VcpuExit::IoOut { port, .. } => assert_eq!(port, PioPort::new(0x3f9)),
            other => panic!("expected marker IoOut after resuming cx=0 rep insb, got {other:?}"),
        }
    }

    eprintln!(
        "rep_insb: exit_sizes={exit_sizes:?}, extra_exits_after_flag={extra_exits}, completed={completed}, cx={}, rip={:#x}",
        regs.rcx, regs.rip,
    );
}

#[test]
fn kick_during_in_kernel_hlt_returns_eintr() {
    // hlt; jmp $
    let code = [0xf4, 0xeb, 0xfe];
    let signal = KickSignal::install().unwrap();
    let (_vm, _page, vcpu) = vcpu::tests::setup_real_mode_vcpu(&code);

    let (tx, rx) = mpsc::channel();
    let barrier = Barrier::new(2);
    let round1_done = AtomicBool::new(false);
    let round2_done = AtomicBool::new(false);

    thread::scope(|s| {
        let handle = s.spawn(|| {
            let (mut bound, kicker) = vcpu.bind_to_current_thread(signal).unwrap();
            tx.send(kicker).unwrap();

            // Round 1: execute `hlt` and block inside the in-kernel irqchip until kicked.
            barrier.wait();
            loop {
                match bound.run().unwrap() {
                    VcpuExit::Interrupted => {}
                    other => panic!("expected Interrupted during hlt round 1, got {other:?}"),
                }
                let regs = bound.vcpu().regs().unwrap();
                // Retry only if a kick arrived before KVM executed `hlt`.
                if regs.rip != 0x1000 {
                    let mp = bound.vcpu().mp_state().unwrap();
                    assert_eq!(mp.mp_state, KVM_MP_STATE_HALTED);
                    assert_eq!(regs.rip, 0x1001);
                    eprintln!(
                        "kick_during_hlt round 1: mp_state={}, rip={:#x}",
                        mp.mp_state, regs.rip,
                    );
                    break;
                }
            }
            round1_done.store(true, Ordering::Release);

            // Round 2: re-enter KVM_RUN while still HALTED and confirm another kick wakes it.
            barrier.wait();
            match bound.run().unwrap() {
                VcpuExit::Interrupted => {}
                other => panic!("expected Interrupted during hlt round 2, got {other:?}"),
            }
            let regs = bound.vcpu().regs().unwrap();
            let mp = bound.vcpu().mp_state().unwrap();
            assert_eq!(mp.mp_state, KVM_MP_STATE_HALTED);
            assert_eq!(regs.rip, 0x1001);
            eprintln!(
                "kick_during_hlt round 2: mp_state={}, rip={:#x}",
                mp.mp_state, regs.rip,
            );
            round2_done.store(true, Ordering::Release);
        });

        let kicker = rx.recv().unwrap();

        // Round 1 kick loop.
        barrier.wait();
        thread::sleep(Duration::from_millis(10));
        let start = Instant::now();
        while !round1_done.load(Ordering::Acquire) {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "timed out waiting for kicked HALTED vCPU in round 1"
            );
            let _ = kicker.kick();
            thread::sleep(Duration::from_millis(5));
        }

        // Round 2 kick loop.
        barrier.wait();
        thread::sleep(Duration::from_millis(10));
        let start = Instant::now();
        while !round2_done.load(Ordering::Acquire) {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "timed out waiting for kicked HALTED vCPU in round 2"
            );
            let _ = kicker.kick();
            thread::sleep(Duration::from_millis(5));
        }

        handle.join().unwrap();
    });
}
