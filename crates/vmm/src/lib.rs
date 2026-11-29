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
    let ctx = Arc::new(ctx);
    let mut runtime = lifecycle::Runtime::new(ctx.clone());
    let mut requests_open = true;
    loop {
        let control = tokio::select! {
            request = server.recv(), if requests_open => match request {
                Some(request) => match server.dispatch(request, &runtime.vmm, &ctx) {
                    Some(input) => runtime.input(input),
                    _ => lifecycle::LoopControl::Continue,
                },
                None => { requests_open = false; lifecycle::LoopControl::Continue },
            },
            event = runtime.next_event() => match event {
                lifecycle::RuntimeEvent::Task(event) => runtime.completed(event),
                lifecycle::RuntimeEvent::Retained(scene) => runtime.retained(scene),
                lifecycle::RuntimeEvent::Report(id, report) => runtime.input(lifecycle::Input::Vcpu(id, report)),
                lifecycle::RuntimeEvent::ReportsClosed => runtime.reports_closed(),
                lifecycle::RuntimeEvent::Deadline => runtime.timeout(),
            },
        };
        server.complete(runtime.take_replies());
        if let lifecycle::LoopControl::Exit(facts) = control {
            logger::info_unlimited!("VMM exit facts: {facts:?}");
            server.finish();
            return if lifecycle::derive_exit_code(&facts) == 0 {
                Ok(())
            } else {
                Err(anyhow::anyhow!("VMM exited with faults: {facts:?}"))
            };
        }
    }
}
