mod arch;
mod devices;
mod host;
#[allow(
    dead_code,
    reason = "snapshot and memory hotplug KVM wrappers are not wired in yet"
)]
mod kvm;
#[allow(
    dead_code,
    reason = "some accessors are only exercised by tests so far"
)]
mod lifecycle;
mod machine;
#[cfg(test)]
mod memlab;
mod process_ctx;
#[cfg(test)]
mod smoke;
#[allow(dead_code, reason = "some report fields are only read by tests so far")]
mod vcpu;
mod vmm_main;
mod vmm_server;

use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::{Context, Result};

use crate::host::HostCapabilities;
use crate::kvm::KickSignal;
pub use crate::kvm::KvmContext;
pub use crate::lifecycle::{HostSignal, VmmExit};
pub use crate::process_ctx::ProcessContext;
use crate::vmm_main::Shell;
use crate::vmm_server::VmmServer;
pub use crate::vmm_server::{SendError, SignalForwarder, VmmClient};

pub fn start(ctx: ProcessContext) -> Result<(VmmClient, SignalForwarder)> {
    let kick = KickSignal::install().context("install vCPU kick signal handler")?;
    let shell = Shell {
        ctx,
        kick,
        host: HostCapabilities::probe(),
    };
    let (server, tx, signals) = vmm_server::channels();

    let thread_handle = thread::Builder::new()
        .name("vmm-main".into())
        .spawn(move || run_vmm_thread(server, shell))
        .context("spawn vmm-main thread")?;

    let client = VmmClient {
        thread_handle: Arc::new(Mutex::new(Some(thread_handle))),
        tx,
    };
    Ok((client, signals))
}

#[tokio::main(flavor = "local")]
async fn run_vmm_thread(server: VmmServer, shell: Shell) -> VmmExit {
    vmm_main::run(server, shell).await
}
