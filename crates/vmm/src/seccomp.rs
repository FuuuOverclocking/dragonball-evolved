//! The baseline x86-64 Linux syscall boundary.
//!
//! Install on the VMM thread before opening KVM, building a VM, or spawning its
//! workers. Existing threads are not synchronized; subsequently created threads
//! inherit the filter. Installation is irreversible and errors must be fatal to
//! VMM initialization, not silently ignored.
//!
//! This is a syscall allowlist, not a filesystem jail: snapshot and disk paths
//! still require validation by the caller. Ioctl requests are matched exactly,
//! including direction and size, without assuming stable descriptor numbers.

#[cfg(not(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
)))]
compile_error!("the baseline seccomp filter requires x86-64 Linux with the native 64-bit ABI");

use std::io;
use std::mem::size_of;

use anyhow::{Context, Result};
use kvm_bindings::*;
use libc::sock_filter;

const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;
const X32_SYSCALL_BIT: u32 = 0x4000_0000;
// Offsets in Linux UAPI struct seccomp_data, not in a host-dependent Rust struct.
const NR_OFFSET: u32 = 0;
const ARCH_OFFSET: u32 = 4;
const ARGS_OFFSET: u32 = 16;
const LOAD: u16 = (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16;
const EQUAL: u16 = (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16;
const BITS_SET: u16 = (libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K) as u16;
const AND: u16 = (libc::BPF_ALU | libc::BPF_AND | libc::BPF_K) as u16;
const RETURN: u16 = (libc::BPF_RET | libc::BPF_K) as u16;
const DENY: u32 = libc::SECCOMP_RET_ERRNO | libc::EPERM as u32;

// Linux x86-64 _IOC layout. FAM ioctls encode only their fixed UAPI header size.
const fn kvm_ioctl(direction: u32, number: u32, size: usize) -> u32 {
    assert!(size < (1 << 14));
    (direction << 30) | ((size as u32) << 16) | (KVMIO << 8) | number
}

const fn kvm_io(number: u32) -> u32 {
    kvm_ioctl(0, number, 0)
}

const fn kvm_read<T>(number: u32) -> u32 {
    kvm_ioctl(2, number, size_of::<T>())
}

const fn kvm_write<T>(number: u32) -> u32 {
    kvm_ioctl(1, number, size_of::<T>())
}

const fn kvm_read_write<T>(number: u32) -> u32 {
    kvm_ioctl(3, number, size_of::<T>())
}

const IOCTLS: &[u32] = &[
    // /dev/kvm: initialization, feature discovery, CPUID and MSR discovery.
    kvm_io(0x00),                         // KVM_GET_API_VERSION
    kvm_io(0x01),                         // KVM_CREATE_VM
    kvm_read_write::<kvm_msr_list>(0x02), // KVM_GET_MSR_INDEX_LIST
    kvm_io(0x03),                         // KVM_CHECK_EXTENSION
    kvm_io(0x04),                         // KVM_GET_VCPU_MMAP_SIZE
    kvm_read_write::<kvm_cpuid2>(0x05),   // KVM_GET_SUPPORTED_CPUID
    kvm_read_write::<kvm_cpuid2>(0x09),   // KVM_GET_EMULATED_CPUID
    kvm_read_write::<kvm_msr_list>(0x0a), // KVM_GET_MSR_FEATURE_INDEX_LIST
    // VM: RAM slots, legacy platform, PCI interrupt/event delivery and snapshot.
    kvm_io(0x41),                                   // KVM_CREATE_VCPU
    kvm_write::<kvm_dirty_log>(0x42),               // KVM_GET_DIRTY_LOG
    kvm_write::<kvm_userspace_memory_region>(0x46), // KVM_SET_USER_MEMORY_REGION
    kvm_io(0x47),                                   // KVM_SET_TSS_ADDR
    kvm_write::<u64>(0x48),                         // KVM_SET_IDENTITY_MAP_ADDR
    kvm_io(0x60),                                   // KVM_CREATE_IRQCHIP
    kvm_write::<kvm_irq_level>(0x61),               // KVM_IRQ_LINE
    kvm_read_write::<kvm_irqchip>(0x62),            // KVM_GET_IRQCHIP
    kvm_read::<kvm_irqchip>(0x63),                  // KVM_SET_IRQCHIP (UAPI uses _IOR)
    kvm_write::<kvm_irq_routing>(0x6a),             // KVM_SET_GSI_ROUTING
    kvm_write::<kvm_irqfd>(0x76),                   // KVM_IRQFD
    kvm_write::<kvm_pit_config>(0x77),              // KVM_CREATE_PIT2
    kvm_write::<kvm_ioeventfd>(0x79),               // KVM_IOEVENTFD
    kvm_write::<kvm_clock_data>(0x7b),              // KVM_SET_CLOCK
    kvm_read::<kvm_clock_data>(0x7c),               // KVM_GET_CLOCK
    kvm_read::<kvm_pit_state2>(0x9f),               // KVM_GET_PIT2
    kvm_write::<kvm_pit_state2>(0xa0),              // KVM_SET_PIT2
    kvm_write::<kvm_msi>(0xa5),                     // KVM_SIGNAL_MSI
    // vCPU: execution, PVH setup and complete baseline architectural state.
    kvm_io(0x80),                       // KVM_RUN
    kvm_read::<kvm_regs>(0x81),         // KVM_GET_REGS
    kvm_write::<kvm_regs>(0x82),        // KVM_SET_REGS
    kvm_read::<kvm_sregs>(0x83),        // KVM_GET_SREGS
    kvm_write::<kvm_sregs>(0x84),       // KVM_SET_SREGS
    kvm_read_write::<kvm_msrs>(0x88),   // KVM_GET_MSRS
    kvm_write::<kvm_msrs>(0x89),        // KVM_SET_MSRS
    kvm_read::<kvm_fpu>(0x8c),          // KVM_GET_FPU
    kvm_write::<kvm_fpu>(0x8d),         // KVM_SET_FPU
    kvm_read::<kvm_lapic_state>(0x8e),  // KVM_GET_LAPIC
    kvm_write::<kvm_lapic_state>(0x8f), // KVM_SET_LAPIC
    kvm_write::<kvm_cpuid2>(0x90),      // KVM_SET_CPUID2
    kvm_read_write::<kvm_cpuid2>(0x91), // KVM_GET_CPUID2
    kvm_read::<kvm_mp_state>(0x98),     // KVM_GET_MP_STATE
    kvm_write::<kvm_mp_state>(0x99),    // KVM_SET_MP_STATE
    kvm_io(0x9a),                       // KVM_NMI
    kvm_read::<kvm_vcpu_events>(0x9f),  // KVM_GET_VCPU_EVENTS
    kvm_write::<kvm_vcpu_events>(0xa0), // KVM_SET_VCPU_EVENTS
    kvm_read::<kvm_debugregs>(0xa1),    // KVM_GET_DEBUGREGS
    kvm_write::<kvm_debugregs>(0xa2),   // KVM_SET_DEBUGREGS
    kvm_io(0xa2),                       // KVM_SET_TSC_KHZ
    kvm_io(0xa3),                       // KVM_GET_TSC_KHZ
    kvm_write::<kvm_enable_cap>(0xa3),  // KVM_ENABLE_CAP (VM or vCPU)
    kvm_read::<kvm_xsave>(0xa4),        // KVM_GET_XSAVE
    kvm_write::<kvm_xsave>(0xa5),       // KVM_SET_XSAVE (also FAM-enabled state)
    kvm_read::<kvm_xcrs>(0xa6),         // KVM_GET_XCRS
    kvm_write::<kvm_xcrs>(0xa7),        // KVM_SET_XCRS
    kvm_io(0xad),                       // KVM_KVMCLOCK_CTRL
    kvm_read::<kvm_xsave>(0xcf),        // KVM_GET_XSAVE2
    // Console: raw terminal setup, window size and nonblocking Unix sockets.
    libc::TCGETS as u32,
    libc::TCSETS as u32,
    libc::TCSETSW as u32,
    libc::TCSETSF as u32,
    libc::TCGETS2 as u32,
    libc::TCSETS2 as u32,
    libc::TCSETSW2 as u32,
    libc::TCSETSF2 as u32,
    libc::TCSBRK as u32,
    libc::TCXONC as u32,
    libc::TCFLSH as u32,
    libc::TIOCGWINSZ as u32,
    libc::TIOCSWINSZ as u32,
    libc::TIOCGPGRP as u32,
    libc::FIONBIO as u32,
    libc::FIONREAD as u32,
    // Read-only geometry for raw block-device backing files. No destructive
    // block, arbitrary filesystem, TIOCSTI, VFIO, vhost or encryption ioctls.
    0x8008_1272, // BLKGETSIZE64: _IOR(0x12, 114, size_t)
    libc::BLKSSZGET as u32,
    libc::BLKPBSZGET as u32,
];

const SYSCALLS: &[libc::c_long] = &[
    // Disk, console, log and snapshot I/O, including atomic publication and
    // directory fsync. No pathname arguments can be dereferenced by cBPF.
    libc::SYS_read,
    libc::SYS_write,
    libc::SYS_readv,
    libc::SYS_writev,
    libc::SYS_pread64,
    libc::SYS_pwrite64,
    libc::SYS_preadv,
    libc::SYS_pwritev,
    libc::SYS_preadv2,
    libc::SYS_pwritev2,
    libc::SYS_lseek,
    libc::SYS_open,
    libc::SYS_openat,
    libc::SYS_close,
    libc::SYS_dup,
    libc::SYS_dup2,
    libc::SYS_dup3,
    libc::SYS_fstat,
    libc::SYS_stat,
    libc::SYS_lstat,
    libc::SYS_newfstatat,
    libc::SYS_statx,
    libc::SYS_access,
    libc::SYS_faccessat,
    libc::SYS_faccessat2,
    libc::SYS_readlink,
    libc::SYS_readlinkat,
    libc::SYS_getcwd,
    libc::SYS_getdents64,
    libc::SYS_mkdir,
    libc::SYS_mkdirat,
    libc::SYS_rmdir,
    libc::SYS_unlink,
    libc::SYS_unlinkat,
    libc::SYS_rename,
    libc::SYS_renameat,
    libc::SYS_renameat2,
    libc::SYS_ftruncate,
    libc::SYS_fallocate,
    libc::SYS_fsync,
    libc::SYS_fdatasync,
    libc::SYS_fadvise64,
    libc::SYS_flock,
    // Guest memory, heap, thread stacks and their teardown.
    libc::SYS_mmap,
    libc::SYS_munmap,
    libc::SYS_mremap,
    libc::SYS_mprotect,
    libc::SYS_madvise,
    libc::SYS_brk,
    // Rust/glibc thread startup, synchronization and signal handling.
    libc::SYS_set_tid_address,
    libc::SYS_set_robust_list,
    libc::SYS_rseq,
    libc::SYS_futex,
    libc::SYS_futex_waitv,
    libc::SYS_sched_yield,
    libc::SYS_sched_getaffinity,
    libc::SYS_sched_setaffinity,
    libc::SYS_sigaltstack,
    libc::SYS_rt_sigaction,
    libc::SYS_rt_sigprocmask,
    libc::SYS_rt_sigreturn,
    libc::SYS_rt_sigtimedwait,
    libc::SYS_rt_sigsuspend,
    libc::SYS_tgkill,
    // Tokio/mio, device events and timekeeping.
    libc::SYS_epoll_create1,
    libc::SYS_epoll_ctl,
    libc::SYS_epoll_wait,
    libc::SYS_epoll_pwait,
    libc::SYS_epoll_pwait2,
    libc::SYS_poll,
    libc::SYS_ppoll,
    libc::SYS_select,
    libc::SYS_pselect6,
    libc::SYS_eventfd2,
    libc::SYS_pipe2,
    libc::SYS_timerfd_create,
    libc::SYS_timerfd_settime,
    libc::SYS_timerfd_gettime,
    libc::SYS_signalfd4,
    libc::SYS_nanosleep,
    libc::SYS_clock_nanosleep,
    libc::SYS_clock_gettime,
    libc::SYS_clock_getres,
    libc::SYS_gettimeofday,
    libc::SYS_time,
    // Unix console/control sockets; creation is separately domain-constrained.
    libc::SYS_bind,
    libc::SYS_listen,
    libc::SYS_connect,
    libc::SYS_accept,
    libc::SYS_accept4,
    libc::SYS_getsockname,
    libc::SYS_getpeername,
    libc::SYS_getsockopt,
    libc::SYS_setsockopt,
    libc::SYS_sendto,
    libc::SYS_recvfrom,
    libc::SYS_sendmsg,
    libc::SYS_recvmsg,
    libc::SYS_shutdown,
    // Runtime discovery and termination. Resource-limit changes are not allowed.
    libc::SYS_getpid,
    libc::SYS_gettid,
    libc::SYS_getuid,
    libc::SYS_geteuid,
    libc::SYS_getgid,
    libc::SYS_getegid,
    libc::SYS_getrandom,
    libc::SYS_getrlimit,
    libc::SYS_uname,
    libc::SYS_sysinfo,
    libc::SYS_exit,
    libc::SYS_exit_group,
];

const THREAD_REQUIRED: u32 = (libc::CLONE_VM | libc::CLONE_SIGHAND | libc::CLONE_THREAD) as u32;
// musl pthread_create includes CLONE_DETACHED, which Linux ignores for clone.
const THREAD_ALLOWED: u32 = THREAD_REQUIRED
    | (libc::CLONE_FS
        | libc::CLONE_FILES
        | libc::CLONE_SYSVSEM
        | libc::CLONE_DETACHED
        | libc::CLONE_SETTLS
        | libc::CLONE_PARENT_SETTID
        | libc::CLONE_CHILD_SETTID
        | libc::CLONE_CHILD_CLEARTID) as u32;

fn instruction(code: u16, jt: u8, jf: u8, k: u32) -> sock_filter {
    sock_filter { code, jt, jf, k }
}

fn load(offset: u32) -> sock_filter {
    instruction(LOAD, 0, 0, offset)
}

fn ret(action: u32) -> sock_filter {
    instruction(RETURN, 0, 0, action)
}

fn require_equal(body: &mut Vec<sock_filter>, value: u32) {
    body.push(instruction(EQUAL, 1, 0, value));
    body.push(ret(DENY));
}

fn argument_offset(index: u32) -> u32 {
    assert!(index < 6);
    ARGS_OFFSET + index * 8
}

fn load_u32_argument(body: &mut Vec<sock_filter>, index: u32) {
    // Reject noncanonical high halves rather than accidentally checking only
    // part of a 64-bit argument. All allowed values here are nonnegative u32s.
    body.push(load(argument_offset(index) + 4));
    require_equal(body, 0);
    body.push(load(argument_offset(index)));
}

fn allow_values(body: &mut Vec<sock_filter>, values: &[u32]) {
    for &value in values {
        body.push(instruction(EQUAL, 0, 1, value));
        body.push(ret(libc::SECCOMP_RET_ALLOW));
    }
    body.push(ret(DENY));
}

fn rule(program: &mut Vec<sock_filter>, syscall: libc::c_long, body: Vec<sock_filter>) {
    // Every body terminates on every path, so a failed dispatch retains the
    // syscall-number accumulator. Conditional jumps are forward and bounded.
    let skip = u8::try_from(body.len()).expect("one syscall rule exceeds a cBPF jump");
    program.push(instruction(EQUAL, 0, skip, syscall as u32));
    program.extend(body);
}

/// Pure compilation: fixed policy data in, deterministic kernel cBPF out.
fn program() -> Vec<sock_filter> {
    let mut program = vec![
        load(ARCH_OFFSET),
        instruction(EQUAL, 1, 0, AUDIT_ARCH_X86_64),
        ret(libc::SECCOMP_RET_KILL_PROCESS),
        load(NR_OFFSET),
        // x32 shares AUDIT_ARCH_X86_64 but has a distinct syscall convention.
        instruction(BITS_SET, 0, 1, X32_SYSCALL_BIT),
        ret(libc::SECCOMP_RET_KILL_PROCESS),
    ];
    for &syscall in SYSCALLS {
        rule(&mut program, syscall, vec![ret(libc::SECCOMP_RET_ALLOW)]);
    }

    // musl takes a signed int request, unlike glibc's unsigned long. Accept
    // zero extension, or sign extension only when the low word is negative.
    // Both paths reload the low word for the unchanged exact request allowlist.
    let mut ioctl = vec![
        load(argument_offset(1) + 4),
        instruction(EQUAL, 5, 0, 0),
        instruction(EQUAL, 1, 0, u32::MAX),
        ret(DENY),
        load(argument_offset(1)),
        instruction(BITS_SET, 1, 0, 1 << 31),
        ret(DENY),
        load(argument_offset(1)),
    ];
    allow_values(&mut ioctl, IOCTLS);
    rule(&mut program, libc::SYS_ioctl, ioctl);

    let mut clone = Vec::new();
    load_u32_argument(&mut clone, 0);
    clone.push(instruction(BITS_SET, 0, 1, !THREAD_ALLOWED));
    clone.push(ret(DENY));
    clone.push(instruction(AND, 0, 0, THREAD_REQUIRED));
    require_equal(&mut clone, THREAD_REQUIRED);
    clone.push(ret(libc::SECCOMP_RET_ALLOW));
    rule(&mut program, libc::SYS_clone, clone);
    // cBPF cannot inspect clone3's pointed-to flags. ENOSYS is intentional:
    // glibc's pthread_create falls back to the flag-constrained clone syscall.
    rule(
        &mut program,
        libc::SYS_clone3,
        vec![ret(libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32)],
    );

    for syscall in [libc::SYS_socket, libc::SYS_socketpair] {
        let mut socket = Vec::new();
        load_u32_argument(&mut socket, 0);
        require_equal(&mut socket, libc::AF_UNIX as u32);
        load_u32_argument(&mut socket, 2);
        require_equal(&mut socket, 0);
        load_u32_argument(&mut socket, 1);
        // Only Unix stream/seqpacket consoles, with optional mio creation flags.
        for kind in [libc::SOCK_STREAM, libc::SOCK_SEQPACKET] {
            for flags in [
                0,
                libc::SOCK_CLOEXEC,
                libc::SOCK_NONBLOCK,
                libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            ] {
                socket.push(instruction(EQUAL, 0, 1, (kind | flags) as u32));
                socket.push(ret(libc::SECCOMP_RET_ALLOW));
            }
        }
        socket.push(ret(DENY));
        rule(&mut program, syscall, socket);
    }

    let mut fcntl = Vec::new();
    load_u32_argument(&mut fcntl, 1);
    allow_values(
        &mut fcntl,
        &[
            libc::F_DUPFD as u32,
            libc::F_DUPFD_CLOEXEC as u32,
            libc::F_GETFD as u32,
            libc::F_SETFD as u32,
            libc::F_GETFL as u32,
            libc::F_SETFL as u32,
        ],
    );
    rule(&mut program, libc::SYS_fcntl, fcntl);

    let mut prctl = Vec::new();
    load_u32_argument(&mut prctl, 0);
    allow_values(
        &mut prctl,
        &[
            libc::PR_SET_NAME as u32,
            libc::PR_GET_NAME as u32,
            libc::PR_GET_NO_NEW_PRIVS as u32,
            libc::PR_GET_SECCOMP as u32,
        ],
    );
    rule(&mut program, libc::SYS_prctl, prctl);

    let mut prlimit = vec![load(argument_offset(2))];
    require_equal(&mut prlimit, 0);
    prlimit.push(load(argument_offset(2) + 4));
    require_equal(&mut prlimit, 0);
    prlimit.push(ret(libc::SECCOMP_RET_ALLOW));
    rule(&mut program, libc::SYS_prlimit64, prlimit);

    // All other syscalls, including exec, ptrace, bpf, mount, userfaultfd,
    // io_uring, namespaces, fork, module loading and seccomp manipulation fail.
    program.push(ret(DENY));
    program
}

/// Apply the effective baseline allowlist to this thread and future descendants.
///
/// Requires no privilege and adds no dependency on stable KVM fd numbers. A
/// failed installation returns an error; callers must not start an unsandboxed VM.
/// Other already-running threads are deliberately not affected.
pub fn apply() -> Result<()> {
    let mut instructions = program();
    let len = u16::try_from(instructions.len()).context("seccomp program is too large")?;
    let filter = libc::sock_fprog {
        len,
        filter: instructions.as_mut_ptr(),
    };
    // SAFETY: PR_SET_NO_NEW_PRIVS takes scalar arguments only; setting it to 1
    // irrevocably prevents privilege acquisition on this thread and descendants.
    if unsafe {
        libc::prctl(
            libc::PR_SET_NO_NEW_PRIVS,
            1 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
        )
    } != 0
    {
        return Err(io::Error::last_os_error()).context("set seccomp no_new_privs");
    }
    // SAFETY: filter and its initialized instruction buffer remain alive and
    // unmodified throughout prctl. The kernel verifies and copies the buffer
    // synchronously; no pointer is retained after this call returns.
    if unsafe {
        libc::prctl(
            libc::PR_SET_SECCOMP,
            libc::SECCOMP_MODE_FILTER as libc::c_ulong,
            &filter as *const libc::sock_fprog,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
        )
    } != 0
    {
        return Err(io::Error::last_os_error()).context("install baseline seccomp filter");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs::{self, File, OpenOptions};
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::fs::FileExt;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::ExitStatusExt;
    use std::path::PathBuf;
    use std::process::{Command, Output};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use kvm_ioctls::{Cap, IoEventAddress, Kvm, NoDatamatch, VcpuExit};
    use vmm_sys_util::eventfd::EventFd;

    use super::*;

    const CHILD_CASE: &str = "DRAGONBALL_SECCOMP_TEST_CASE";
    const CHILD_DIR: &str = "DRAGONBALL_SECCOMP_TEST_DIR";

    // Interpret only the small instruction language generated above. Kernel
    // installation in subprocess tests additionally checks the real verifier.
    fn evaluate(arch: u32, syscall: u32, args: [u64; 6]) -> u32 {
        let instructions = program();
        let mut accumulator = 0;
        let mut pc = 0;
        for _ in 0..instructions.len() {
            let instruction = &instructions[pc];
            pc += 1;
            match instruction.code {
                LOAD => {
                    accumulator = match instruction.k {
                        NR_OFFSET => syscall,
                        ARCH_OFFSET => arch,
                        offset if (ARGS_OFFSET..ARGS_OFFSET + 48).contains(&offset) => {
                            let offset = offset - ARGS_OFFSET;
                            let arg = args[(offset / 8) as usize];
                            (arg >> ((offset % 8) * 8)) as u32
                        }
                        offset => panic!("unexpected load offset {offset}"),
                    };
                }
                EQUAL | BITS_SET => {
                    let condition = if instruction.code == EQUAL {
                        accumulator == instruction.k
                    } else {
                        accumulator & instruction.k != 0
                    };
                    pc += usize::from(if condition {
                        instruction.jt
                    } else {
                        instruction.jf
                    });
                }
                AND => accumulator &= instruction.k,
                RETURN => return instruction.k,
                code => panic!("unexpected opcode {code}"),
            }
            assert!(pc < instructions.len(), "jump outside program");
        }
        panic!("program did not terminate");
    }

    fn action(syscall: libc::c_long, args: [u64; 6]) -> u32 {
        evaluate(AUDIT_ARCH_X86_64, syscall as u32, args)
    }

    #[test]
    fn architecture_guard_and_default_denial() {
        let instructions = program();
        assert!(instructions.len() < 4096);
        // Bounded forward successors imply termination on every program path.
        for (pc, instruction) in instructions.iter().enumerate() {
            if instruction.code != RETURN {
                for jump in [instruction.jt, instruction.jf] {
                    assert!(pc + 1 + usize::from(jump) < instructions.len());
                }
            }
        }
        assert_eq!(
            SYSCALLS.len(),
            SYSCALLS.iter().collect::<BTreeSet<_>>().len()
        );
        assert_eq!(IOCTLS.len(), IOCTLS.iter().collect::<BTreeSet<_>>().len());
        for syscall in 0..1024 {
            assert_eq!(
                evaluate(0x4000_0003, syscall, [0; 6]),
                libc::SECCOMP_RET_KILL_PROCESS
            );
            assert_eq!(
                evaluate(AUDIT_ARCH_X86_64, syscall | X32_SYSCALL_BIT, [0; 6]),
                libc::SECCOMP_RET_KILL_PROCESS
            );
            // Legacy untagged x32 syscall numbers also have no allowlist entry.
            if (512..=547).contains(&syscall) {
                assert_eq!(evaluate(AUDIT_ARCH_X86_64, syscall, [0; 6]), DENY);
            }
        }
        for &syscall in SYSCALLS {
            assert_eq!(action(syscall, [u64::MAX; 6]), libc::SECCOMP_RET_ALLOW);
        }
        for syscall in [
            libc::SYS_execve,
            libc::SYS_execveat,
            libc::SYS_ptrace,
            libc::SYS_bpf,
            libc::SYS_mount,
            libc::SYS_userfaultfd,
            libc::SYS_fork,
            libc::SYS_vfork,
            libc::SYS_unshare,
            libc::SYS_setns,
            libc::SYS_io_uring_setup,
            libc::SYS_seccomp,
            libc::SYS_process_vm_writev,
            libc::SYS_open_by_handle_at,
        ] {
            assert_eq!(action(syscall, [0; 6]), DENY);
        }
        assert_eq!(evaluate(AUDIT_ARCH_X86_64, 0x3fff_ffff, [0; 6]), DENY);
    }

    #[test]
    fn ioctl_requests_are_exact_and_descriptor_independent() {
        // Explicit UAPI values detect accidental direction/size regressions in
        // the const encoder, including the counterintuitive GET/SET directions.
        assert_eq!(kvm_read_write::<kvm_cpuid2>(0x05), 0xc008_ae05);
        assert_eq!(kvm_read::<kvm_xsave>(0xcf), 0x9000_aecf);
        assert_eq!(kvm_read::<kvm_lapic_state>(0x8e), 0x8400_ae8e);
        assert_eq!(kvm_read::<kvm_irqchip>(0x63), 0x8208_ae63);
        for &request in IOCTLS {
            for fd in [0, 3, 29, 1001] {
                for extended in [request as u64, request as i32 as i64 as u64] {
                    assert_eq!(
                        action(libc::SYS_ioctl, [fd, extended, 0, 0, 0, 0]),
                        libc::SECCOMP_RET_ALLOW,
                        "request {extended:#018x} on fd {fd}"
                    );
                }
            }
            assert_eq!(
                action(libc::SYS_ioctl, [3, (1 << 32) | request as u64, 0, 0, 0, 0]),
                DENY
            );
            if request & (1 << 31) == 0 {
                assert_eq!(
                    action(
                        libc::SYS_ioctl,
                        [3, 0xffff_ffff_0000_0000 | request as u64, 0, 0, 0, 0]
                    ),
                    DENY
                );
            }
        }
        for request in [
            0,
            0xffff_ffff,
            libc::TIOCSTI as u32,
            kvm_io(0xfe),
            kvm_read::<kvm_regs>(0x82),
            kvm_io(0x82),
            kvm_read_write::<libc::c_ulong>(0xba),
        ] {
            for high in [0, 1 << 32, 0xffff_ffff_0000_0000] {
                assert_eq!(
                    action(libc::SYS_ioctl, [3, high | request as u64, 0, 0, 0, 0]),
                    DENY
                );
            }
        }
    }

    #[test]
    fn constrained_thread_socket_and_control_arguments() {
        for flags in [
            THREAD_ALLOWED & !(libc::CLONE_DETACHED as u32),
            THREAD_ALLOWED | libc::CLONE_DETACHED as u32,
        ] {
            assert_eq!(
                action(libc::SYS_clone, [flags as u64, 0, 0, 0, 0, 0]),
                libc::SECCOMP_RET_ALLOW
            );
        }
        assert_eq!(
            action(libc::SYS_clone3, [0; 6]),
            libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32
        );
        for flags in [
            0,
            libc::SIGCHLD as u64,
            libc::CLONE_VM as u64,
            libc::CLONE_DETACHED as u64,
            THREAD_ALLOWED as u64 | libc::CLONE_NEWUSER as u64,
            THREAD_ALLOWED as u64 | libc::CLONE_PTRACE as u64,
            THREAD_ALLOWED as u64 | (1 << 32),
            THREAD_ALLOWED as u64 | 0xffff_ffff_0000_0000,
        ] {
            assert_eq!(action(libc::SYS_clone, [flags, 0, 0, 0, 0, 0]), DENY);
        }
        for syscall in [libc::SYS_socket, libc::SYS_socketpair] {
            assert_eq!(
                action(
                    syscall,
                    [
                        libc::AF_UNIX as u64,
                        (libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK) as u64,
                        0,
                        0,
                        0,
                        0
                    ]
                ),
                libc::SECCOMP_RET_ALLOW
            );
            for args in [
                [libc::AF_INET as u64, libc::SOCK_STREAM as u64, 0, 0, 0, 0],
                [libc::AF_UNIX as u64, libc::SOCK_RAW as u64, 0, 0, 0, 0],
                [libc::AF_UNIX as u64, libc::SOCK_STREAM as u64, 1, 0, 0, 0],
            ] {
                assert_eq!(action(syscall, args), DENY);
            }
            for index in 0..3 {
                for high in [1 << 32, 0xffff_ffff_0000_0000] {
                    let mut args = [libc::AF_UNIX as u64, libc::SOCK_STREAM as u64, 0, 0, 0, 0];
                    args[index] |= high;
                    assert_eq!(action(syscall, args), DENY);
                }
            }
        }
        assert_eq!(
            action(
                libc::SYS_prctl,
                [libc::PR_SET_SECCOMP as u64, 0, 0, 0, 0, 0]
            ),
            DENY
        );
        assert_eq!(action(libc::SYS_prlimit64, [0, 0, 1 << 32, 0, 0, 0]), DENY);
        assert_eq!(action(libc::SYS_prlimit64, [0; 6]), libc::SECCOMP_RET_ALLOW);
        assert_eq!(
            action(libc::SYS_fcntl, [3, libc::F_SETOWN as u64, 0, 0, 0, 0]),
            DENY
        );
    }

    fn child(case: &str) -> Output {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "dragonball-seccomp-{}-{nonce}-{case}",
            std::process::id()
        ));
        fs::create_dir(&dir).unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "seccomp::tests::sandbox_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD_CASE, case)
            .env(CHILD_DIR, &dir)
            .output()
            .unwrap();
        fs::remove_dir_all(dir).unwrap();
        output
    }

    fn assert_child_success(case: &str) {
        let output = child(case);
        assert!(
            output.status.success(),
            "{case}: {}\n{}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("test result: ok. 1 passed"),
            "the requested sandbox test did not execute"
        );
    }

    #[test]
    fn kernel_denies_dangerous_calls_and_workers_inherit() {
        assert_child_success("deny");
    }

    #[test]
    fn kernel_rejects_foreign_and_x32_abis() {
        for case in ["i386", "x32"] {
            let output = child(case);
            assert_eq!(
                output.status.signal(),
                Some(libc::SIGSYS),
                "{case}: {:?}\n{}\n{}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[test]
    fn filtered_snapshot_file_io() {
        assert_child_success("files");
    }

    #[test]
    fn filtered_unix_console_tokio_signals_and_threads() {
        assert_child_success("runtime");
    }

    #[test]
    fn filtered_terminal_ioctls() {
        assert_child_success("terminal");
    }

    #[test]
    fn filtered_kvm_execution_and_snapshot_ioctls() {
        // Probe outside the sandbox. Once accessible, any failure in the
        // filtered subprocess is a failure, never a seccomp-induced skip.
        match Kvm::new().and_then(|kvm| kvm.create_vm()) {
            Ok(vm) => drop(vm),
            Err(error) => {
                eprintln!(
                    "KVM smoke skipped: unfiltered /dev/kvm or KVM_CREATE_VM unavailable: {error}"
                );
                return;
            }
        }
        assert_child_success("kvm");
    }

    #[test]
    fn sandbox_child() {
        let Ok(case) = std::env::var(CHILD_CASE) else {
            return;
        };
        let dir = PathBuf::from(std::env::var_os(CHILD_DIR).unwrap());
        // PTY creation is test fixture setup, not a baseline VMM capability.
        // In particular the installed filter does not allow TIOCSPTLCK.
        let terminal = (case == "terminal").then(open_pty);
        // SAFETY: rlimit is initialized and borrowed for the synchronous call;
        // zero core limits affect only this isolated test process.
        let result = unsafe {
            libc::setrlimit(
                libc::RLIMIT_CORE,
                &libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                },
            )
        };
        assert_eq!(result, 0);
        // SAFETY: alarm takes only a scalar timeout and arms a process-local
        // watchdog before filtering. A stuck KVM_RUN cannot hang cargo forever.
        unsafe { libc::alarm(30) };
        apply().unwrap();
        match case.as_str() {
            "deny" => deny_calls_and_inheritance(),
            "files" => snapshot_files(&dir),
            "runtime" => console_runtime(&dir),
            "terminal" => terminal_ioctls(terminal.unwrap()),
            "kvm" => kvm_smoke(),
            "x32" => {
                // SAFETY: getpid has no pointers or other arguments. This ABI
                // probe executes only in the child expected to die with SIGSYS.
                unsafe { libc::syscall(libc::SYS_getpid | X32_SYSCALL_BIT as libc::c_long) };
                panic!("x32 ABI escaped the filter");
            }
            "i386" => {
                // SAFETY: i386 getpid (20) takes no arguments or pointers. The
                // documented int 0x80 scratch registers are marked clobbered;
                // only this disposable child is expected to die with SIGSYS.
                unsafe {
                    std::arch::asm!("int 0x80", inlateout("eax") 20u32 => _,
                    lateout("r8") _, lateout("r9") _, lateout("r10") _, lateout("r11") _,
                    options(nostack));
                }
                panic!("i386 ABI escaped the filter");
            }
            case => panic!("unknown sandbox test case {case}"),
        }
    }

    fn raw_syscall(syscall: libc::c_long, args: [libc::c_ulong; 6]) -> libc::c_long {
        // SAFETY: test callers use pointer-free operations or null/invalid
        // pointers which the kernel must validate. No userspace memory is
        // dereferenced by this wrapper, and all tests run in disposable children.
        unsafe {
            libc::syscall(
                syscall, args[0], args[1], args[2], args[3], args[4], args[5],
            )
        }
    }

    fn expect_errno(syscall: libc::c_long, args: [libc::c_ulong; 6], errno: i32) {
        assert_eq!(
            raw_syscall(syscall, args),
            -1,
            "syscall {syscall} unexpectedly succeeded"
        );
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(errno),
            "syscall {syscall}"
        );
    }

    fn deny_calls_and_inheritance() {
        assert_eq!(
            raw_syscall(
                libc::SYS_prctl,
                [libc::PR_GET_NO_NEW_PRIVS as u64, 0, 0, 0, 0, 0]
            ),
            1
        );
        assert_eq!(
            raw_syscall(
                libc::SYS_prctl,
                [libc::PR_GET_SECCOMP as u64, 0, 0, 0, 0, 0]
            ),
            libc::SECCOMP_MODE_FILTER as libc::c_long
        );
        for syscall in [
            libc::SYS_execve,
            libc::SYS_execveat,
            libc::SYS_bpf,
            libc::SYS_mount,
            libc::SYS_userfaultfd,
            libc::SYS_io_uring_setup,
            libc::SYS_seccomp,
        ] {
            expect_errno(syscall, [0; 6], libc::EPERM);
        }
        expect_errno(
            libc::SYS_ptrace,
            [libc::PTRACE_PEEKDATA as u64, u64::MAX, 0, 0, 0, 0],
            libc::EPERM,
        );
        expect_errno(
            libc::SYS_ioctl,
            [0, u64::from(libc::TIOCSTI as u32), 0, 0, 0, 0],
            libc::EPERM,
        );
        expect_errno(
            libc::SYS_ioctl,
            [0, kvm_io(0xfe) as u64, 0, 0, 0, 0],
            libc::EPERM,
        );
        expect_errno(
            libc::SYS_socket,
            [libc::AF_INET as u64, libc::SOCK_STREAM as u64, 0, 0, 0, 0],
            libc::EPERM,
        );
        expect_errno(libc::SYS_clone3, [0; 6], libc::ENOSYS);
        // Allowed requests must reach the kernel, even with an invalid fd, and
        // return EBADF rather than the filter's EPERM. This exercises every
        // allowlist request against the real installed program.
        for &request in IOCTLS {
            for extended in [request as u64, request as i32 as i64 as u64] {
                expect_errno(
                    libc::SYS_ioctl,
                    [u64::MAX, extended, 0, 0, 0, 0],
                    libc::EBADF,
                );
            }
        }
        std::thread::Builder::new()
            .name("seccomp-worker".into())
            .spawn(|| {
                expect_errno(libc::SYS_bpf, [0; 6], libc::EPERM);
                let event = EventFd::new(libc::EFD_CLOEXEC | libc::EFD_NONBLOCK).unwrap();
                event.write(7).unwrap();
                assert_eq!(event.read().unwrap(), 7);
                std::thread::sleep(Duration::from_millis(1));
            })
            .unwrap()
            .join()
            .unwrap();
    }

    fn snapshot_files(dir: &std::path::Path) {
        let subdir = dir.join("snapshot");
        fs::create_dir(&subdir).unwrap();
        let temporary = subdir.join("ram.tmp");
        let published = subdir.join("ram.bin");
        let mut file = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&temporary)
            .unwrap();
        file.write_all(b"snapshot-header").unwrap();
        file.set_len(8192).unwrap();
        file.write_all_at(b"guest-page", 4096).unwrap();
        file.sync_data().unwrap();
        file.sync_all().unwrap();
        fs::rename(&temporary, &published).unwrap();
        File::open(&subdir).unwrap().sync_all().unwrap();
        let restored = File::open(&published).unwrap();
        assert_eq!(restored.metadata().unwrap().len(), 8192);
        let mut page = [0; 10];
        restored.read_exact_at(&mut page, 4096).unwrap();
        assert_eq!(&page, b"guest-page");
        assert_eq!(fs::read_dir(&subdir).unwrap().count(), 1);
        fs::remove_file(&published).unwrap();
        fs::remove_dir(&subdir).unwrap();
    }

    fn console_runtime(dir: &std::path::Path) {
        let (mut local, mut remote) = UnixStream::pair().unwrap();
        local
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let worker = std::thread::spawn(move || {
            remote.write_all(b"console").unwrap();
            let mut reply = [0; 2];
            remote.read_exact(&mut reply).unwrap();
            assert_eq!(&reply, b"ok");
        });
        let mut message = [0; 7];
        local.read_exact(&mut message).unwrap();
        assert_eq!(&message, b"console");
        local.write_all(b"ok").unwrap();
        worker.join().unwrap();

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                let path = dir.join("console.sock");
                let listener = tokio::net::UnixListener::bind(&path).unwrap();
                let server = tokio::spawn(async move {
                    let (stream, _) = listener.accept().await.unwrap();
                    loop {
                        stream.readable().await.unwrap();
                        let mut message = [0; 4];
                        match stream.try_read(&mut message) {
                            Ok(size) => {
                                assert_eq!(&message[..size], b"ping");
                                break;
                            }
                            Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                            Err(error) => panic!("console read: {error}"),
                        }
                    }
                });
                let stream = tokio::net::UnixStream::connect(&path).await.unwrap();
                loop {
                    stream.writable().await.unwrap();
                    match stream.try_write(b"ping") {
                        Ok(size) => {
                            assert_eq!(size, 4);
                            break;
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                        Err(error) => panic!("console write: {error}"),
                    }
                }
                server.await.unwrap();
                fs::remove_file(path).unwrap();
                tokio::time::sleep(Duration::from_millis(1)).await;
                let mut signal =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::user_defined1())
                        .unwrap();
                let pid = raw_syscall(libc::SYS_getpid, [0; 6]);
                let tid = raw_syscall(libc::SYS_gettid, [0; 6]);
                assert_eq!(
                    raw_syscall(
                        libc::SYS_tgkill,
                        [pid as u64, tid as u64, libc::SIGUSR1 as u64, 0, 0, 0]
                    ),
                    0
                );
                assert_eq!(signal.recv().await, Some(()));
            })
            .await
            .unwrap();
        });
    }

    fn open_pty() -> (OwnedFd, OwnedFd) {
        let mut master = -1;
        let mut slave = -1;
        // SAFETY: both fd outputs are valid writable integers. Optional name,
        // termios and window-size pointers are null, requesting kernel defaults.
        // This runs before installation and gives the child its own fixture.
        let result = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        assert_eq!(result, 0, "openpty: {}", io::Error::last_os_error());
        // SAFETY: successful openpty transfers two distinct live descriptors to
        // us; no other owner exists and each OwnedFd closes its descriptor once.
        unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) }
    }

    fn terminal_ioctls((master, slave): (OwnedFd, OwnedFd)) {
        let mut attributes = std::mem::MaybeUninit::<libc::termios>::uninit();
        // SAFETY: tcgetattr writes an entire termios to the valid output buffer;
        // the slave fd is live and the buffer remains borrowed until return.
        let result = unsafe { libc::tcgetattr(slave.as_raw_fd(), attributes.as_mut_ptr()) };
        assert_eq!(result, 0, "tcgetattr: {}", io::Error::last_os_error());
        // SAFETY: the successful tcgetattr call initialized the complete buffer.
        let mut attributes = unsafe { attributes.assume_init() };
        // SAFETY: cfmakeraw modifies only this live, initialized termios value.
        unsafe { libc::cfmakeraw(&mut attributes) };
        // SAFETY: the slave fd is live and the initialized attributes are
        // borrowed synchronously for tcsetattr's termios ioctl.
        let result = unsafe { libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &attributes) };
        assert_eq!(result, 0, "tcsetattr: {}", io::Error::last_os_error());
        let window = libc::winsize {
            ws_row: 25,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: the request expects a winsize pointer; this initialized value
        // is readable for the entire ioctl and the fd is still live.
        let result = unsafe { libc::ioctl(slave.as_raw_fd(), libc::TIOCSWINSZ, &window) };
        assert_eq!(result, 0);
        let mut observed = std::mem::MaybeUninit::<libc::winsize>::uninit();
        // SAFETY: the matching request writes a complete winsize into the
        // allocated output buffer; initialization is checked before access.
        let result =
            unsafe { libc::ioctl(slave.as_raw_fd(), libc::TIOCGWINSZ, observed.as_mut_ptr()) };
        assert_eq!(result, 0);
        // SAFETY: TIOCGWINSZ succeeded and initialized the complete winsize.
        let observed = unsafe { observed.assume_init() };
        assert_eq!((observed.ws_row, observed.ws_col), (25, 80));
        let nonblocking: libc::c_int = 1;
        // SAFETY: FIONBIO reads one initialized integer through this pointer;
        // the live descriptor and pointer remain valid during the ioctl.
        let result = unsafe { libc::ioctl(master.as_raw_fd(), libc::FIONBIO, &nonblocking) };
        assert_eq!(result, 0);
        expect_errno(
            libc::SYS_ioctl,
            [
                slave.as_raw_fd() as u64,
                u64::from(libc::TIOCSTI as u32),
                0,
                0,
                0,
                0,
            ],
            libc::EPERM,
        );
    }

    fn kvm_smoke() {
        use vm_memory::{GuestAddress, GuestMemoryBackend, GuestMemoryMmap};
        // Deliberately perturb the fd allocation before opening KVM.
        let files: Vec<_> = (0..13).map(|_| File::open("/dev/null").unwrap()).collect();
        let kvm = Kvm::new().unwrap();
        assert!(kvm.as_raw_fd() > files.last().unwrap().as_raw_fd());
        assert_eq!(kvm.get_api_version(), KVM_API_VERSION as i32);
        let mut cpuid = kvm.get_supported_cpuid(KVM_MAX_CPUID_ENTRIES).unwrap();
        let request = kvm_read_write::<kvm_cpuid2>(0x05) as i32 as i64 as libc::c_ulong;
        assert_eq!(request, 0xffff_ffff_c008_ae05);
        // SAFETY: the FAM buffer is live and allocated for at least nent entries.
        // syscall preserves the full signed request, unlike libc::ioctl's ABI.
        let result = unsafe {
            libc::syscall(
                libc::SYS_ioctl,
                kvm.as_raw_fd(),
                request,
                cpuid.as_mut_fam_struct_ptr(),
            )
        };
        assert_eq!(
            result,
            0,
            "sign-extended KVM_GET_SUPPORTED_CPUID: {}",
            io::Error::last_os_error()
        );
        assert!(!cpuid.as_slice().is_empty());
        assert!(!kvm.get_msr_index_list().unwrap().as_slice().is_empty());
        let memory = GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(0x1000), 4096)]).unwrap();
        let vm = kvm.create_vm().unwrap();
        vm.set_tss_address(0xfffb_d000).unwrap();
        vm.set_identity_map_address(0xfffb_c000).unwrap();
        vm.create_irq_chip().unwrap();
        vm.create_pit2(kvm_pit_config::default()).unwrap();
        let memory_region = kvm_userspace_memory_region {
            slot: 0,
            flags: KVM_MEM_LOG_DIRTY_PAGES,
            guest_phys_addr: 0x1000,
            memory_size: 4096,
            userspace_addr: memory.get_host_address(GuestAddress(0x1000)).unwrap() as u64,
        };
        // SAFETY: this page-aligned mapping is live, writable, and exactly 4096
        // bytes. It remains owned until after the VM and vCPU fds are dropped.
        unsafe {
            vm.set_user_memory_region(memory_region).unwrap();
        }
        use vm_memory::Bytes;
        // mov dx,0x3f8; mov al,0x2a; out dx,al. Stop at the userspace I/O exit
        // rather than HLT, which would block with an in-kernel irqchip.
        memory
            .write_slice(&[0xba, 0xf8, 0x03, 0xb0, 0x2a, 0xee], GuestAddress(0x1000))
            .unwrap();
        let mut vcpu = vm.create_vcpu(0).unwrap();
        vcpu.set_cpuid2(&cpuid).unwrap();
        assert!(
            !vcpu
                .get_cpuid2(KVM_MAX_CPUID_ENTRIES)
                .unwrap()
                .as_slice()
                .is_empty()
        );
        let mut sregs = vcpu.get_sregs().unwrap();
        sregs.cs.base = 0;
        sregs.cs.selector = 0;
        vcpu.set_sregs(&sregs).unwrap();
        vcpu.set_regs(&kvm_regs {
            rip: 0x1000,
            rflags: 2,
            ..Default::default()
        })
        .unwrap();
        loop {
            match vcpu.run() {
                Ok(VcpuExit::IoOut(port, bytes)) => {
                    assert_eq!(port, 0x3f8);
                    assert_eq!(bytes, &[0x2a]);
                    break;
                }
                Err(error) if error.errno() == libc::EINTR => continue,
                result => panic!("unexpected KVM_RUN result: {result:?}"),
            }
        }
        vcpu.set_regs(&vcpu.get_regs().unwrap()).unwrap();
        vcpu.set_sregs(&vcpu.get_sregs().unwrap()).unwrap();
        vcpu.set_fpu(&vcpu.get_fpu().unwrap()).unwrap();
        vcpu.set_lapic(&vcpu.get_lapic().unwrap()).unwrap();
        vcpu.set_mp_state(vcpu.get_mp_state().unwrap()).unwrap();
        vcpu.set_vcpu_events(&vcpu.get_vcpu_events().unwrap())
            .unwrap();
        vcpu.set_debug_regs(&vcpu.get_debug_regs().unwrap())
            .unwrap();
        let mut msrs = Msrs::from_entries(&[kvm_msr_entry {
            index: 0x174,
            ..Default::default()
        }])
        .unwrap();
        assert_eq!(vcpu.get_msrs(&mut msrs).unwrap(), 1);
        assert_eq!(vcpu.set_msrs(&msrs).unwrap(), 1);
        if kvm.check_extension(Cap::Xcrs) {
            vcpu.set_xcrs(&vcpu.get_xcrs().unwrap()).unwrap();
        }
        if kvm.check_extension(Cap::Xsave) {
            let _legacy_xsave = vcpu.get_xsave().unwrap();
            let size = vm.check_extension_int(Cap::Xsave2);
            if size > 0 {
                let extra = (size as usize)
                    .saturating_sub(size_of::<kvm_xsave>())
                    .div_ceil(size_of::<u32>());
                let mut xsave = Xsave::new(extra).unwrap();
                // SAFETY: allocated for the kernel-reported XSAVE2 size. No
                // dynamic xstate permissions can change here (arch_prctl is
                // denied), and this buffer remains live through both ioctls.
                unsafe {
                    vcpu.get_xsave2(&mut xsave).unwrap();
                    vcpu.set_xsave2(&xsave).unwrap();
                }
            } else {
                let xsave = vcpu.get_xsave().unwrap();
                // SAFETY: without XSAVE2, the kernel uses the legacy fixed-size
                // kvm_xsave buffer, and this filter denies dynamic arch_prctl.
                unsafe {
                    vcpu.set_xsave(&xsave).unwrap();
                }
            }
        }
        for chip_id in [
            KVM_IRQCHIP_PIC_MASTER,
            KVM_IRQCHIP_PIC_SLAVE,
            KVM_IRQCHIP_IOAPIC,
        ] {
            let mut chip = kvm_irqchip {
                chip_id,
                ..Default::default()
            };
            vm.get_irqchip(&mut chip).unwrap();
            vm.set_irqchip(&chip).unwrap();
        }
        let mut clock = vm.get_clock().unwrap();
        clock.flags = 0;
        vm.set_clock(&clock).unwrap();
        vm.set_pit2(&vm.get_pit2().unwrap()).unwrap();
        assert_eq!(vm.get_dirty_log(0, 4096).unwrap().len(), 1);
        let event = EventFd::new(libc::EFD_CLOEXEC | libc::EFD_NONBLOCK).unwrap();
        vm.register_irqfd(&event, 4).unwrap();
        vm.unregister_irqfd(&event, 4).unwrap();
        let addr = IoEventAddress::Pio(0xc000);
        vm.register_ioevent(&event, &addr, NoDatamatch).unwrap();
        vm.unregister_ioevent(&event, &addr, NoDatamatch).unwrap();
        drop(vcpu);
        drop(vm);
        drop(memory);
    }
}
