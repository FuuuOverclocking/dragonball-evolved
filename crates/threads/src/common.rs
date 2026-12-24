//! What several threads need, for the same reason.
//!
//! These are the system calls that glibc on x86-64 uses. Another libc may use others.

use std::process;

use libc::{PROT_EXEC, SYS_mmap, SYS_mprotect};
use seccomp::{Arg, Rules};

/// Reads what the kernel tells a process at its start, such as the page size. Not in libc yet.
const PR_GET_AUXV: libc::c_int = 0x4155_5856;

/// What every thread needs to run Rust code, allocate memory, wait for others, end, and tell why it
/// panicked or crashed.
///
/// To be called by the process that the filter is for: it can only signal itself.
pub(crate) fn any_thread() -> Rules {
    let no_code = |index| [Arg::lacks(index, PROT_EXEC as u32)];
    let rules = Rules::new()
        .allow([
            // Write to files, to the log after a crash, and to eventfds to wake others.
            libc::SYS_write,
            libc::SYS_close,
            // Locks and channels.
            libc::SYS_futex,
            libc::SYS_sched_yield,
            // The allocator, stacks, and `HashMap`.
            libc::SYS_brk,
            libc::SYS_madvise,
            libc::SYS_mremap,
            libc::SYS_munmap,
            libc::SYS_getrandom,
            // Time. The first is only a system call if the host has no TSC to rely on.
            libc::SYS_clock_gettime,
            libc::SYS_clock_nanosleep,
            libc::SYS_nanosleep,
            // Signal handlers, among them the one that logs crashes.
            libc::SYS_restart_syscall,
            libc::SYS_rt_sigaction,
            libc::SYS_rt_sigprocmask,
            libc::SYS_rt_sigreturn,
            libc::SYS_sigaltstack,
            libc::SYS_getpid,
            libc::SYS_gettid,
            // The bounds of the stack.
            libc::SYS_sched_getaffinity,
            libc::SYS_exit,
        ])
        .allow_if(SYS_mmap, no_code(2))
        .allow_if(SYS_mprotect, no_code(2))
        // For `abort`, and to end with the signal that crashed the thread.
        .allow_if(libc::SYS_tgkill, [Arg::is(0, process::id())])
        // Debug builds check that a file is open before they close it.
        .allow_if(libc::SYS_fcntl, [Arg::is(1, libc::F_GETFD as u32)]);
    [libc::PR_GET_NAME, PR_GET_AUXV]
        .into_iter()
        .fold(rules, |rules, option| {
            rules.allow_if(libc::SYS_prctl, [Arg::is(0, option as u32)])
        })
}

/// What it takes to create threads, plus what those do before they install filters of their own.
///
/// glibc only falls back to `clone` if there is no `clone3`, whose flags are out of sight for a
/// filter. So this also allows to create processes, but none that could run another program.
pub(crate) fn creating_threads() -> Rules {
    let set_filter = [Arg::is(0, libc::SECCOMP_SET_MODE_FILTER)];
    any_thread()
        .allow([
            libc::SYS_clone,
            libc::SYS_clone3,
            libc::SYS_rseq,
            libc::SYS_set_robust_list,
        ])
        .allow_if(libc::SYS_prctl, [Arg::is(0, libc::PR_SET_NAME as u32)])
        .allow_if(
            libc::SYS_prctl,
            [Arg::is(0, libc::PR_SET_NO_NEW_PRIVS as u32)],
        )
        .allow_if(libc::SYS_seccomp, set_filter)
}

/// What a runtime of tokio needs that waits for sockets, other threads and time.
pub(crate) fn async_runtime() -> Rules {
    Rules::new().allow([
        libc::SYS_epoll_create1,
        libc::SYS_epoll_ctl,
        libc::SYS_epoll_pwait,
        libc::SYS_epoll_wait,
        libc::SYS_eventfd2,
        libc::SYS_fcntl,
        libc::SYS_read,
    ])
}

/// What it takes to read any file, without a way to create or change one.
pub(crate) fn reading_files() -> Rules {
    let access = libc::O_WRONLY | libc::O_RDWR | libc::O_CREAT | libc::O_TRUNC;
    Rules::new()
        .allow([
            libc::SYS_lseek,
            libc::SYS_read,
            libc::SYS_readlink,
            libc::SYS_statx,
        ])
        .allow_if(libc::SYS_openat, [Arg::lacks(2, access as u32)])
}
