use std::os::fd::RawFd;

use anyhow::{Context, Result};
use api::config::{Config, SeccompMode};
use logger_backend::FlushGuard;
use rustix::event::{self, EventfdFlags};
use rustix::io::Errno;
use rustix::process::{self, Resource};
use threads::Mode;

use crate::signals::ShutdownSignals;

// Size the fd table is pre-expanded to, big enough for most use cases.
const FDTABLE_SIZE: u64 = 4096;

pub fn init(cfg: &Config) -> Result<(FlushGuard, ShutdownSignals)> {
    // Ensure all created files (e.g. sockets) are only accessible by this user.
    process::umask(0o077.into());

    // Pre-expand fd table. This has to happen before the process spawns its first
    // thread, the log thread included, or the kernel stops taking the shortcut
    // described below.
    expand_fdtable().context("pre-expand fd table")?;

    limit_malloc_arenas();

    // Before the first thread, because those that exist already are not confined.
    let mode = match cfg.dragonball.seccomp {
        SeccompMode::Enforce => Mode::Enforce,
        SeccompMode::Log => Mode::Log,
        SeccompMode::Off => Mode::Off,
    };
    threads::init(mode).context("prepare the threads of the process")?;

    // Install the handlers of the signals that shut the VMM down and block
    // them, so that every thread spawned from now on inherits the mask. This
    // has to happen before the first one, the log thread included.
    let shutdown_signals = ShutdownSignals::install()?;

    // Let a writer that crosses RLIMIT_FSIZE see EFBIG and handle it as its own
    // fault, instead of the default action killing the whole VMM. Children
    // inherit this across `exec`, and `std::process::Command` only resets
    // SIGPIPE, so a child that should not inherit it has to reset it itself.
    // SAFETY: `SIG_IGN` installs no handler, and sigaction cannot fail for a
    // catchable signal.
    unsafe { libc::signal(libc::SIGXFSZ, libc::SIG_IGN) };

    // Setup logger. This also installs the crash log handlers.
    let logger_config =
        logger_backend::Config::from_api(cfg.dragonball.logger.clone(), cfg.dragonball.id.clone());
    let flush_guard = logger_backend::init(logger_config).context("setup logger")?;

    logger_backend::install_panic_hook();

    Ok((flush_guard, shutdown_signals))
}

/// Sets how many arenas `malloc` may use to what it would choose by itself.
///
/// Otherwise it looks up the number of CPUs once it has created eight, on whatever thread that
/// happens, and most threads are not allowed to open files.
fn limit_malloc_arenas() {
    // SAFETY: This only reads a system parameter.
    let cpus = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) }.max(1);
    let arenas = cpus
        .saturating_mul(8)
        .try_into()
        .unwrap_or(libc::c_int::MAX);
    // SAFETY: This changes a number in the allocator, which takes its lock for that.
    unsafe { libc::mallopt(libc::M_ARENA_MAX, arenas) };
}

// This is a best-effort solution to the latency induced by the RCU
// synchronization that happens in the kernel whenever the file descriptor table
// fills up.
// The table has initially 64 entries on amd64 and every time it fills up, a new
// table is created, double the size of the current one, and the entries are
// copied to the new table. The filesystem code that does this uses
// synchronize_rcu() to ensure all preexisting RCU read-side critical sections
// have completed:
//
//     https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/fs/file.c?h=v6.9.1#n162
//
// Rust programs that create lots of file handles or use
// {File,EventFd}::try_clone() to share them are impacted by this issue. This
// behavior is quite noticeable in the snapshot restore scenario, the latency is
// a big chunk of the total time required to start cloud-hypervisor and restore
// the snapshot.
//
// The kernel has an optimization in code, where it doesn't call
// synchronize_rcu() if there is only one thread in the process. We can take
// advantage of this optimization by expanding the descriptor table at
// application start, when it has only one thread.
//
// The code tries to resize the table to an adequate size for most use cases,
// 4096, this way we avoid any expansion that might take place later.
pub fn expand_fdtable() -> Result<()> {
    // A `None` soft limit means unlimited.
    let table_size = process::getrlimit(Resource::Nofile)
        .current
        .map_or(FDTABLE_SIZE, |soft_limit| soft_limit.min(FDTABLE_SIZE));

    // The first 3 handles are stdin, stdout, stderr. We don't want to touch
    // any of them.
    if table_size <= 3 {
        return Ok(());
    }

    let dummy_evt = event::eventfd(0, EventfdFlags::CLOEXEC).context("create dummy eventfd")?;

    // Duplicating onto the last slot of the desired table is what makes the
    // kernel grow the table; the duplicate is closed right away, the enlarged
    // table stays. `EMFILE` means no slot that high is free, i.e. the table
    // already has the size we want.
    match rustix::io::fcntl_dupfd_cloexec(&dummy_evt, table_size as RawFd - 1) {
        Ok(_) | Err(Errno::MFILE) => Ok(()),
        Err(e) => Err(e).context("duplicate dummy eventfd"),
    }
}
