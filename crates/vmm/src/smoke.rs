//! End-to-end single-vCPU PVH boot smoke test against a real Linux kernel image.

use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use kvm_bindings::Msrs;
use memory::{HostMemory, boot_guest_memory, host_page_size, project_memslots};
use primitive::VcpuId;
use vmm_sys_util::eventfd::{EFD_NONBLOCK, EventFd};

use crate::arch::x86_64::cpu::{
    boot_fpu, boot_msrs, patch_cpuid, pvh_regs, pvh_sregs, set_lint_delivery_modes, write_boot_gdt,
};
use crate::arch::x86_64::memory::plan_guest_ram;
use crate::arch::x86_64::pvh::load_pvh_kernel;
use crate::arch::x86_64::pvh::tests::guest_kernel;
use crate::devices::serial::{COM1_GSI, SerialPort, com1_offset};
use crate::kvm::{KickSignal, KvmContext, KvmVm, MemslotFlags, VcpuExit};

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

    // Declare `host` first so teardown strictly drops `bound` -> `vm` -> `host`, even on unwind.
    let map = plan_guest_ram(GUEST_RAM_SIZE, host_page_size()).unwrap();
    let mut host = HostMemory::new(GUEST_RAM_SIZE).unwrap();
    host.realize(&map).unwrap();

    let ctx = KvmContext::from_dev_path("/dev/kvm").unwrap();
    let vm = KvmVm::create(&ctx).unwrap();
    vm.disable_slot_zap_all().unwrap();

    for (slot, spec) in project_memslots(&map) {
        let host_addr = host
            .memslot_host_addr(&spec)
            .expect("realized memslot has valid host mapping");
        let flags = MemslotFlags {
            log_dirty_pages: false,
            read_only: spec.read_only,
        };
        // SAFETY: `host` is declared before `vm` and no RAM region is unmapped at runtime, so
        // `host_addr` stays mapped for `spec.range.len()` bytes until after `vm` is dropped.
        unsafe { vm.set_memslot(slot, spec.range, host_addr, flags) }.unwrap();
    }

    let vm = vm.create_irqchip().unwrap();

    // SAFETY: `host` outlives `boot_mem`, no region is unmapped while active, and no vCPU has
    // been created or entered `KVM_RUN` yet.
    let boot_mem = unsafe { boot_guest_memory(&host, &map) }.unwrap();
    let boot = load_pvh_kernel(
        &boot_mem,
        &map,
        &kernel,
        "console=ttyS0 earlyprintk=ttyS0 panic=-1",
    )
    .unwrap();
    write_boot_gdt(&boot_mem).unwrap();
    drop(boot_mem);

    let vcpu = vm.create_vcpu(VcpuId::new(0)).unwrap();

    let mut cpuid = ctx.supported_cpuid().unwrap();
    patch_cpuid(cpuid.as_mut_slice(), VcpuId::new(0), 1);
    vcpu.set_cpuid2(&cpuid).unwrap();

    let msr_entries = boot_msrs();
    let msrs = Msrs::from_entries(&msr_entries).unwrap();
    let written = vcpu.set_msrs(&msrs).unwrap();
    assert_eq!(written, msr_entries.len(), "not all boot MSRs were written");

    let sregs = pvh_sregs(vcpu.sregs().unwrap());
    vcpu.set_sregs(&sregs).unwrap();
    vcpu.set_regs(&pvh_regs(boot)).unwrap();
    vcpu.set_fpu(&boot_fpu()).unwrap();

    let mut lapic = vcpu.lapic().unwrap();
    set_lint_delivery_modes(&mut lapic);
    vcpu.set_lapic(&lapic).unwrap();

    let irq_evt = EventFd::new(EFD_NONBLOCK).unwrap();
    vm.register_irqfd(&irq_evt, COM1_GSI).unwrap();
    let mut serial = SerialPort::new(irq_evt, Vec::new());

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

        let _finish_guard = SignalDoneOnDrop(&done);
        loop {
            match bound.run().unwrap() {
                VcpuExit::IoOut { port, data } => {
                    if let Some(offset) = com1_offset(port) {
                        for &byte in data {
                            serial.pio_write(offset, byte).unwrap();
                        }
                        if let Some(line) = complete_banner_line(serial.output()) {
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
        drop(_finish_guard);
        watchdog.join().unwrap();
    });

    if let Some(line) = banner {
        eprintln!("PVH boot reached serial banner in {elapsed:?}: {line}");
    } else {
        let out = serial.output();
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
