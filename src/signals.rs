//! Process-directed termination signals that shut the VMM down.
//!
//! SIGINT, SIGTERM and SIGHUP are blocked in every thread but one, the
//! `signals` thread, so the kernel can only deliver them there: no other
//! thread is ever interrupted by them, and a vCPU never leaves `KVM_RUN` for
//! one. They are still delivered rather than fetched while blocked, as
//! `sigwaitinfo` or a signalfd would do, because a debugger only stops the
//! process on a delivered signal: this is what keeps Ctrl-C under gdb breaking
//! into the debugger.
//!
//! The handler only writes the signal and its sender into a pipe. The thread
//! reads the pipe and forwards each signal to the VMM.
//!
//! The fatal signals (SIGSEGV/SIGBUS/SIGILL/SIGFPE/SIGABRT/SIGSYS) belong to
//! the crash log, installed by `logger_backend::init`, and stay unblocked: they
//! arrive on the faulting thread, and a blocked fault signal kills the process
//! without running its handler.
//!
//! Of the rest, `init` ignores SIGXFSZ, and SIGPIPE needs nothing: std ignores
//! it before `main`, so a write to a closed socket fails with `EPIPE`. SIGXCPU
//! keeps its default action, as the VMM is not expected to run under a CPU time
//! limit.

use std::fs::File;
use std::io::Read as _;
use std::os::fd::{BorrowedFd, IntoRawFd as _};
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicI32, Ordering};
use std::{io, mem, ptr, thread};

use anyhow::{Context, Result};
use logger::{error_unlimited, info_unlimited};
use rustix::fs::OFlags;
use rustix::pipe::PipeFlags;
use vmm::{HostSignal, HostSignals, SignalForwarder};
use vmm_sys_util::signal;

const SIGNALS: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];

/// The write end of the pipe, the only thing the handler touches.
static PIPE: AtomicI32 = AtomicI32::new(-1);

/// One delivered signal: its number, then the sender's pid and uid.
const RECORD: usize = 3 * size_of::<u32>();

/// The handlers are installed and the signals blocked in the calling thread;
/// [`ShutdownSignals::listen`] starts the one thread that takes them and hands
/// back what the VMM reads them from.
pub struct ShutdownSignals {
    pipe: File,
    set: libc::sigset_t,
}

impl ShutdownSignals {
    /// Installs the handlers and blocks the signals in the calling thread.
    ///
    /// Call it before the process spawns any thread: every thread spawned
    /// afterwards inherits the mask, while one spawned earlier keeps an empty
    /// mask and would run the handler.
    pub fn install() -> Result<Self> {
        let set = signal::create_sigset(&SIGNALS).context("create shutdown signal set")?;

        // The handler must never block, so its end is non-blocking: a full pipe
        // already holds thousands of signals for the VMM to stop on.
        let (read, write) = rustix::pipe::pipe_with(PipeFlags::CLOEXEC).context("create pipe")?;
        rustix::fs::fcntl_setfl(&write, OFlags::NONBLOCK).context("make pipe non-blocking")?;
        // Deliberately leaked: a signal can arrive at any time until the
        // process is gone.
        PIPE.store(write.into_raw_fd(), Ordering::Relaxed);

        for signo in SIGNALS {
            install_handler(signo, &set)?;
        }

        // SAFETY: `set` is an initialised signal set and a null old set is
        // allowed, which leaves an invalid `how`, not passed here, as the only
        // failure.
        unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &set, ptr::null_mut()) };

        Ok(Self {
            pipe: File::from(read),
            set,
        })
    }

    /// Spawns the `signals` thread, which unblocks the signals for itself and
    /// forwards each one it receives to the returned [`HostSignals`]. Signals
    /// that arrived since [`ShutdownSignals::install`] are pending and
    /// delivered right away.
    pub fn listen(self) -> Result<HostSignals> {
        let (forwarder, signals) = vmm::signal_channel();
        thread::Builder::new()
            .name("signals".into())
            .spawn(move || self.run(&forwarder))
            .context("spawn signals thread")?;
        Ok(signals)
    }

    fn run(mut self, forwarder: &SignalForwarder) {
        // SAFETY: as in `install`.
        unsafe { libc::pthread_sigmask(libc::SIG_UNBLOCK, &self.set, ptr::null_mut()) };

        // This thread is the only one the signals can reach, so whether reading
        // them fails or panics, it stays, and the next one takes its default
        // action: the process never stops answering to them.
        match panic::catch_unwind(AssertUnwindSafe(|| self.forward(forwarder))) {
            // The write end is never closed, so this is unreachable in practice.
            Ok(error) => error_unlimited!(
                "Reading shutdown signals failed, restoring their default action: {error}"
            ),
            // The panic hook has already logged what happened.
            Err(_) => error_unlimited!(
                "Forwarding shutdown signals panicked, restoring their default action"
            ),
        }
        for signo in SIGNALS {
            // SAFETY: `SIG_DFL` installs no handler, and sigaction cannot fail
            // for a catchable signal.
            unsafe { libc::signal(signo, libc::SIG_DFL) };
        }
        loop {
            thread::park();
        }
    }

    /// Forwards every signal the handler records, until reading one fails.
    fn forward(&mut self, forwarder: &SignalForwarder) -> io::Error {
        loop {
            let mut record = [0u8; RECORD];
            if let Err(e) = self.pipe.read_exact(&mut record) {
                return e;
            }
            let [signo, pid, uid] = decode(&record);
            let (signal, name) = match signo as libc::c_int {
                libc::SIGINT => (HostSignal::Int, "SIGINT"),
                libc::SIGTERM => (HostSignal::Term, "SIGTERM"),
                libc::SIGHUP => (HostSignal::Hup, "SIGHUP"),
                _ => continue,
            };
            info_unlimited!("Received {name} from pid {pid} (uid {uid}), shutting down");
            forwarder.forward(signal);
        }
    }
}

/// `sigaction` and `signal` stay on libc, as in the crash log: rustix only
/// exposes them through `rustix::runtime`, which is not for a process that
/// links libc.
fn install_handler(signo: libc::c_int, set: &libc::sigset_t) -> Result<()> {
    // SAFETY: an all-zero `sigaction` is a valid starting point; every field
    // this code depends on is written below.
    let mut action: libc::sigaction = unsafe { mem::zeroed() };
    action.sa_sigaction = handler as *const () as usize;
    // A restarted syscall saves the thread from seeing EINTR, and blocking the
    // other shutdown signals keeps the handler from nesting.
    action.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
    action.sa_mask = *set;

    // SAFETY: `action` is fully initialised and `handler` has the signature
    // SA_SIGINFO asks for.
    if unsafe { libc::sigaction(signo, &action, ptr::null_mut()) } < 0 {
        return Err(io::Error::last_os_error()).context("install shutdown signal handler");
    }
    Ok(())
}

extern "C" fn handler(signo: libc::c_int, info: *mut libc::siginfo_t, _context: *mut libc::c_void) {
    let fd = PIPE.load(Ordering::Relaxed);
    if fd < 0 {
        return;
    }

    // SAFETY: the kernel hands an SA_SIGINFO handler a valid siginfo_t that
    // outlives the handler. `si_pid`/`si_uid` hold the sender of a signal sent
    // by a process, and read as zero for one the kernel sends, such as a
    // terminal's SIGINT.
    let (pid, uid) = unsafe { ((*info).si_pid(), (*info).si_uid()) };
    let record = encode([signo as u32, pid as u32, uid]);

    // SAFETY: `install` stored this descriptor and nothing ever closes it.
    let fd = unsafe { BorrowedFd::borrow_raw(fd) };
    // A write this small is atomic, so a record is never split. rustix issues
    // the raw syscall and leaves `errno` alone, which the interrupted code may
    // still be about to read. A full pipe drops the record, while it still
    // holds thousands of signals for the VMM to stop on.
    let _ = rustix::io::write(fd, &record);
}

fn encode(fields: [u32; 3]) -> [u8; RECORD] {
    let mut record = [0u8; RECORD];
    for (bytes, field) in record.as_chunks_mut::<4>().0.iter_mut().zip(fields) {
        *bytes = field.to_ne_bytes();
    }
    record
}

fn decode(record: &[u8; RECORD]) -> [u32; 3] {
    let mut fields = [0u32; 3];
    for (field, bytes) in fields.iter_mut().zip(record.as_chunks::<4>().0) {
        *field = u32::from_ne_bytes(*bytes);
    }
    fields
}

#[cfg(test)]
mod tests {
    use super::{decode, encode};

    #[test]
    fn a_record_decodes_to_what_was_encoded() {
        let fields = [libc::SIGTERM as u32, 4242, u32::MAX];
        assert_eq!(decode(&encode(fields)), fields);
    }
}
