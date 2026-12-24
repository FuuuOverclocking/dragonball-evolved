//! All threads of the process.
//!
//! Clippy sees to it that no thread is created in another way. The exception are the threads on
//! which tokio runs blocking work: `main` waits for other threads on them.

mod thread;

pub use crate::thread::Thread;

macro_rules! threads {
    ($($(#[$doc:meta])* $thread:ident: $name:literal;)*) => {
        $($(#[$doc])* pub static $thread: Thread = Thread::new($name);)*

        /// All of the above.
        pub static ALL: &[&Thread] = &[$(&$thread),*];
    };
}

threads! {
    /// Writes the log.
    LOGGER: "logger";
    /// Takes the signals that shut the VMM down.
    SIGNALS: "signals";
    /// Serves the API.
    API_SERVER: "api-server";
    /// Owns the VM and its devices.
    VMM_MAIN: "vmm-main";

    // Those that `vmm-main` creates.

    /// Runs a vCPU.
    VCPU: "vcpu";
    /// Serves the queue of a disk.
    DISK_WORKER: "disk";
    /// Serves the queues of a virtio console.
    CONSOLE_WORKER: "console";
    /// Writes out what the guest prints.
    CONSOLE: "console";
    /// Saves or loads a snapshot.
    SNAPSHOT: "snapshot";
}
