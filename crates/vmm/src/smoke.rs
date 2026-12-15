//! End-to-end single-vCPU PVH boot smoke test against a real Linux kernel image.

use std::num::NonZeroU8;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::arch::x86_64::pvh::tests::guest_kernel;
use crate::devices::serial::com1_offset;
use crate::devices::serial::testing::CaptureConsole;
use crate::kvm::{KickSignal, KvmContext, VcpuExit};
use crate::machine::{Machine, MachineConfig, build_pvh_machine};

const MIB: u64 = 1 << 20;
const GUEST_RAM_SIZE: u64 = 256 * MIB;
const BOOT_TIMEOUT: Duration = Duration::from_secs(20);
const BANNER_MARKER: &[u8] = b"Linux version";
const FAILURE_TAIL_BYTES: usize = 2048;

struct SignalDoneOnDrop<'a>(&'a AtomicBool);

impl Drop for SignalDoneOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn complete_banner_line(output: &[u8]) -> Option<String> {
    let marker_pos = output
        .windows(BANNER_MARKER.len())
        .position(|w| w == BANNER_MARKER)?;
    let tail = &output[marker_pos..];
    let newline_rel = tail.iter().position(|&b| b == b'\n')?;
    let line_start = output[..marker_pos]
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |i| i + 1);
    let line = &output[line_start..marker_pos + newline_rel];
    Some(
        String::from_utf8_lossy(line)
            .trim_end_matches('\r')
            .to_owned(),
    )
}

#[test]
fn boots_pvh_kernel_to_serial_banner() {
    let Some(kernel) = guest_kernel() else {
        eprintln!("skipping PVH boot smoke test: no guest kernel image found");
        return;
    };

    let ctx = KvmContext::from_dev_path("/dev/kvm").unwrap();
    let config = MachineConfig {
        vcpu_count: NonZeroU8::MIN,
        mem_size: GUEST_RAM_SIZE,
        kernel: &kernel,
        cmdline: "console=ttyS0 earlyprintk=ttyS0 panic=-1",
    };

    // Bind `host` first, then `vm`, then `serial`/`vcpus` so teardown strictly drops
    // `bound` -> `serial` -> `vm` -> `host`, even on panic unwind.
    let console = CaptureConsole::default();
    let Machine {
        host,
        vm,
        mut serial,
        mut vcpus,
    } = build_pvh_machine(&ctx, &config, Box::new(console.clone())).unwrap();
    let vcpu = vcpus.pop().unwrap();

    let signal = KickSignal::install().unwrap();
    let (mut bound, kicker) = vcpu.bind_to_current_thread(signal).unwrap();

    let start = Instant::now();
    let deadline = start + BOOT_TIMEOUT;
    let done = AtomicBool::new(false);
    let mut banner = None;
    let mut stop_reason = None;
    let mut elapsed = Duration::ZERO;

    thread::scope(|scope| {
        let watchdog = scope.spawn(|| {
            while !done.load(Ordering::Acquire) {
                if Instant::now() >= deadline {
                    let _ = kicker.kick();
                    thread::sleep(Duration::from_millis(10));
                } else {
                    thread::sleep(Duration::from_millis(50));
                }
            }
        });

        let finish_guard = SignalDoneOnDrop(&done);
        loop {
            match bound.run().unwrap() {
                VcpuExit::IoOut { port, data } => {
                    if let Some(offset) = com1_offset(port) {
                        for &byte in data {
                            serial.pio_write(offset, byte).unwrap();
                        }
                        if let Some(line) = complete_banner_line(&console.contents()) {
                            banner = Some(line);
                            break;
                        }
                    }
                }
                VcpuExit::IoIn { port, data } => {
                    if let Some(offset) = com1_offset(port) {
                        for byte in data.iter_mut() {
                            *byte = serial.pio_read(offset);
                        }
                    } else {
                        data.fill(0xff);
                    }
                }
                VcpuExit::MmioRead { data, .. } => {
                    data.fill(0xff);
                }
                VcpuExit::MmioWrite { .. } => {}
                VcpuExit::Interrupted => {
                    if Instant::now() >= deadline {
                        stop_reason = Some(format!("boot timed out after {BOOT_TIMEOUT:?}"));
                        break;
                    }
                }
                VcpuExit::Again => {}
                exit @ (VcpuExit::Hlt
                | VcpuExit::Shutdown
                | VcpuExit::SystemEvent { .. }
                | VcpuExit::FailEntry { .. }
                | VcpuExit::InternalError
                | VcpuExit::Unhandled { .. }) => {
                    stop_reason = Some(format!("unexpected vCPU exit: {exit:?}"));
                    break;
                }
            }
        }
        elapsed = start.elapsed();
        drop(finish_guard);
        watchdog.join().unwrap();
    });

    if let Some(line) = banner {
        eprintln!("PVH boot reached serial banner in {elapsed:?}: {line}");
    } else {
        let out = console.contents();
        let tail_start = out.len().saturating_sub(FAILURE_TAIL_BYTES);
        let tail = String::from_utf8_lossy(&out[tail_start..]);
        let regs = bound.vcpu().regs().ok();
        let sregs = bound.vcpu().sregs().ok();
        panic!(
            "PVH boot did not emit `{}` within {elapsed:?} (reason: {stop_reason:?})\n\
             regs: {regs:?}\nsregs: {sregs:?}\nserial tail ({} bytes):\n{tail}",
            String::from_utf8_lossy(BANNER_MARKER),
            out.len(),
        );
    }

    drop(bound);
    drop(vm);
    drop(host);
}
