mod arch;
mod console;
mod devices;
mod duration_tally;
mod endpoint;
mod host;
mod job;
#[allow(
    dead_code,
    reason = "snapshot and memory hotplug KVM wrappers are not wired in yet"
)]
mod kvm;
mod lifecycle;
mod machine;
#[cfg(test)]
mod memlab;
mod pause_waiters;
mod process_ctx;
#[cfg(test)]
#[path = "../../../tests/root_disk/mod.rs"]
mod root_disk;
#[cfg(test)]
mod smoke;
mod snapshot;
mod task;
#[allow(dead_code, reason = "some report fields are only read by tests so far")]
mod vcpu;
mod vmm_main;
mod vmm_server;
mod worker;

use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::{Context, Result};

pub use crate::kvm::KvmContext;
pub use crate::lifecycle::{HostSignal, VmmExit};
pub use crate::process_ctx::ProcessContext;
pub use crate::vmm_server::{HostSignals, SendError, SignalForwarder, VmmClient, signal_channel};

pub fn start(ctx: ProcessContext) -> Result<VmmClient> {
    let (server, tx) = vmm_server::channels();

    let thread_handle = thread::Builder::new()
        .name("vmm-main".into())
        .spawn(move || vmm_main::run(server, ctx))
        .context("spawn vmm-main thread")?;

    let client = VmmClient {
        thread_handle: Arc::new(Mutex::new(Some(thread_handle))),
        tx,
    };
    Ok(client)
}
