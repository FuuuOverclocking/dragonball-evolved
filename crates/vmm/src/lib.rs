#[allow(dead_code, reason = "wired into machine/ and vcpu/ in upcoming work")]
mod arch;
#[allow(dead_code, reason = "wired into machine/ and vcpu/ in upcoming work")]
mod devices;
#[allow(dead_code, reason = "wired into machine/ and vcpu/ in upcoming work")]
mod kvm;
#[allow(dead_code, reason = "wired into vmm_main in upcoming work")]
mod lifecycle;
#[allow(dead_code, reason = "wired into vmm_main in upcoming work")]
mod machine;
#[cfg(test)]
mod memlab;
mod process_ctx;
#[cfg(test)]
mod smoke;
#[allow(dead_code, reason = "wired into vmm_main in upcoming work")]
mod vcpu;
mod vmm_server;

use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::{Context, Result};

pub use crate::kvm::KvmContext;
pub use crate::lifecycle::{HostSignal, VmmExitStatus};
pub use crate::process_ctx::ProcessContext;
use crate::vmm_server::VmmServer;
pub use crate::vmm_server::{SendError, SignalForwarder, VmmClient};

pub fn start(ctx: ProcessContext) -> Result<(VmmClient, SignalForwarder)> {
    let (server, tx, signals) = vmm_server::channels();

    let thread_handle = thread::Builder::new()
        .name("vmm-main".into())
        .spawn(move || vmm_main(server, ctx))
        .context("spawn vmm-main thread")?;

    let client = VmmClient {
        thread_handle: Arc::new(Mutex::new(Some(thread_handle))),
        tx,
    };
    Ok((client, signals))
}

#[tokio::main(flavor = "local")]
async fn vmm_main(mut server: VmmServer, ctx: ProcessContext) -> VmmExitStatus {
    todo!()
}
