//! All threads of the process, with what each of them may ask the host kernel for.
//!
//! [`init`] prepares the seccomp filters once for the whole process. They are not passed around,
//! because a filter gives nobody a right: it only takes rights away.
//!
//! Clippy sees to it that no thread is created in another way. The exception are the threads on
//! which tokio runs blocking work: `main` waits for other threads on them, and they are confined
//! like `main`.

mod common;
mod ioctls;
mod rules;
mod thread;

pub use seccomp::{Error, Mode};

pub use crate::thread::Thread;

macro_rules! threads {
    ($($(#[$doc:meta])* $thread:ident: $name:literal, $rules:path;)*) => {
        $($(#[$doc])* pub static $thread: Thread = Thread::new($name, $rules);)*

        /// All of the above.
        pub static ALL: &[&Thread] = &[$(&$thread),*];
    };
}

threads! {
    /// Sets up the process, then waits until the VMM exits. Not created by us, so it calls
    /// [`Thread::confine`].
    MAIN: "main", rules::main;
    /// Writes the log.
    LOGGER: "logger", rules::logger;
    /// Takes the signals that shut the VMM down.
    SIGNALS: "signals", rules::signals;
    /// Serves the API.
    API_SERVER: "api-server", rules::api_server;
    /// Owns the VM and its devices.
    VMM_MAIN: "vmm-main", rules::vmm_main;

    // Those that `vmm-main` creates. They are confined by its filter too, so its rules have to
    // include theirs.

    /// Runs a vCPU.
    VCPU: "vcpu", rules::vcpu;
    /// Serves the queue of a disk.
    DISK_WORKER: "disk", rules::disk_worker;
    /// Serves the queues of a virtio console.
    CONSOLE_WORKER: "console", rules::console_worker;
    /// Writes out what the guest prints.
    CONSOLE: "console", rules::console;
    /// Saves or loads a snapshot.
    SNAPSHOT: "snapshot", rules::snapshot;
}

/// Prepares the filters of all threads. Those that start before this are not confined, and neither
/// is any thread of a process that never calls this, such as a unit test.
///
/// # Panics
///
/// If called twice.
pub fn init(mode: Mode) -> Result<(), Error> {
    ALL.iter().try_for_each(|thread| thread.prepare(mode))
}
