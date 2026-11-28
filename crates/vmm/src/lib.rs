mod acpi;
mod boot;
mod devices;
mod kvm_context;
mod lifecycle;
mod memory;
mod process_ctx;
mod seccomp;
mod snapshot;
mod vcpu;
mod vmm_server;

use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::{Context, Result};
use tokio::sync::mpsc;

pub use crate::kvm_context::KvmContext;
pub use crate::lifecycle::VmmExitStatus;
pub use crate::process_ctx::ProcessContext;
pub use crate::vmm_server::VmmClient;
use crate::vmm_server::VmmServer;

pub fn start(ctx: ProcessContext) -> Result<VmmClient> {
    let (tx, rx) = mpsc::unbounded_channel();

    let thread_handle = thread::Builder::new()
        .name("vmm-main".into())
        .spawn(move || vmm_main(VmmServer::new(rx), ctx))
        .context("spawn vmm-main thread")?;

    Ok(VmmClient {
        thread_handle: Arc::new(Mutex::new(Some(thread_handle))),
        tx,
    })
}

#[tokio::main(flavor = "local")]
async fn vmm_main(mut server: VmmServer, ctx: ProcessContext) -> VmmExitStatus {
    // Threads spawned after this inherit the filter, including vCPU workers.
    seccomp::apply().context("install VMM seccomp filter")?;
    let mut machine = lifecycle::Machine::Configuring(Default::default());
    let mut requests_open = true;
    loop {
        let input = tokio::select! {
            biased;
            report = machine.next_report() => report.map(|(id, report)| lifecycle::Input::Vcpu(id, report)),
            request = server.recv(), if requests_open => match request {
                Some(request) => server.dispatch(request, &machine, &ctx),
                // Disable the closed channel, but keep processing vCPU
                // reports. A pending future inside this arm would wedge the
                // whole loop after the final API sender was dropped.
                None => { requests_open = false; None },
            },
        };
        let Some(input) = input else { continue };
        let (next, replies) = machine.step(input, &ctx);
        machine = next;
        server.complete(replies);
        if let lifecycle::Machine::Stopped(reason) = &machine {
            server.finish();
            return match reason {
                lifecycle::StopReason::VcpuFault { vcpu, fault } => {
                    Err(anyhow::anyhow!("vCPU {} fault: {fault:?}", vcpu.0))
                }
                _ => Ok(()),
            };
        }
    }
}
