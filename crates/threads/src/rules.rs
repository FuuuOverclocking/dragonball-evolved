//! What each thread may ask the host kernel for.
//!
//! The rules are what the code does plus what glibc and std do on its behalf. A test run with
//! `seccomp = "log"` finds what is missing after a change to either.

use libc::{TCGETS, TCGETS2, TCSETS, TCSETS2, TIOCGWINSZ};
use seccomp::{Arg, Rules};

use crate::common::{any_thread, async_runtime, creating_threads, reading_files};
use crate::ioctls;

/// For waiting until the VMM exits, on a thread that tokio creates for that, and cleaning up. If
/// something fails, this thread itself prints the backtrace of the error.
pub(crate) fn main() -> Rules {
    creating_threads()
        .or(async_runtime())
        .or(resolving_backtraces())
        .allow([libc::SYS_exit_group, libc::SYS_unlink])
}

pub(crate) fn api_server() -> Rules {
    any_thread().or(async_runtime()).allow([
        libc::SYS_accept4,
        libc::SYS_recvmsg,
        libc::SYS_sendmsg,
    ])
}

pub(crate) fn logger() -> Rules {
    any_thread()
        .or(resolving_backtraces())
        // Whether its target is a terminal.
        .or(ioctls(&[TCGETS, TCGETS2].map(|code| code as u32)))
}

pub(crate) fn signals() -> Rules {
    any_thread().allow([libc::SYS_read])
}

pub(crate) fn vcpu() -> Rules {
    any_thread().or(ioctls(&ioctls::BY_VCPU))
}

pub(crate) fn disk_worker() -> Rules {
    any_thread().allow([
        libc::SYS_fdatasync,
        libc::SYS_ppoll,
        libc::SYS_preadv,
        libc::SYS_pwritev,
        libc::SYS_read,
    ])
}

pub(crate) fn console_worker() -> Rules {
    any_thread().allow([libc::SYS_ppoll, libc::SYS_read])
}

pub(crate) fn console() -> Rules {
    any_thread()
}

/// For saving to files, and for reading them and creating the memory of the guest.
pub(crate) fn snapshot() -> Rules {
    any_thread().or(reading_files()).allow([
        libc::SYS_copy_file_range,
        libc::SYS_fcntl,
        libc::SYS_fdatasync,
        libc::SYS_flock,
        libc::SYS_fsync,
        libc::SYS_ftruncate,
        libc::SYS_memfd_create,
        libc::SYS_mkdir,
        libc::SYS_openat,
        libc::SYS_rename,
        libc::SYS_rmdir,
        libc::SYS_sendfile,
        libc::SYS_unlink,
    ])
}

/// Includes the rules of all threads it creates, which could not do what it may not do.
pub(crate) fn vmm_main() -> Rules {
    let children = [
        vcpu(),
        disk_worker(),
        console_worker(),
        console(),
        snapshot(),
    ];
    let own = creating_threads()
        .or(async_runtime())
        .or(ioctls(&ioctls::BY_VMM_MAIN))
        // The terminal of the user, if that is a console of the guest.
        .or(ioctls(
            &[TCGETS, TCGETS2, TCSETS, TCSETS2, TIOCGWINSZ].map(|code| code as u32),
        ))
        // Moves the crash log to another file.
        .allow([libc::SYS_dup3]);
    children.into_iter().fold(Rules::new(), Rules::or).or(own)
}

fn ioctls(codes: &[u32]) -> Rules {
    codes.iter().fold(Rules::new(), |rules, &code| {
        rules.allow_if(libc::SYS_ioctl, [Arg::is(1, code)])
    })
}

/// For reading the executable, its libraries and what `/proc` says about them.
fn resolving_backtraces() -> Rules {
    reading_files().allow([libc::SYS_getcwd])
}
