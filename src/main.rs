use std::mem;
use std::process::ExitCode;

use anyhow::{Context, Result};
use dragonball_evolved::cli::{self, ParsedConfig};
use dragonball_evolved::signals::ShutdownSignals;
use dragonball_evolved::{VERSION, VERSION_LONG, api_server, cmds, init};
use logger::{error_unlimited, info_unlimited};
use vmm::{KvmContext, ProcessContext, VmmExit};

#[tokio::main(flavor = "local")]
async fn main() -> Result<ExitCode> {
    let (cfg, subcommand) = cli::parse().context("parse config from cli")?;

    // Run subcommands that do not require starting a VMM.
    if let Some(cmd) = subcommand {
        cmds::run_subcommand(cmd).await?;
        return Ok(ExitCode::SUCCESS);
    }
    // Setup process environment, including signal handling, logging, etc.
    let (_flush_guard, shutdown_signals) = init::init(&cfg).context("init vmm environment")?;

    info_unlimited!("Dragonball starting, version = {VERSION_LONG}, config = {cfg:?}");

    match start(cfg, shutdown_signals).await {
        Ok(exit) if exit.code() == 0 => {
            info_unlimited!("Dragonball exited cleanly");
            Ok(0.into())
        }
        Ok(exit) => {
            error_unlimited!("Dragonball exited with code {}: {:?}", exit.code(), exit);
            Ok(exit.code().into())
        }
        Err(e) => {
            error_unlimited!("Dragonball exited with error: {e:?}");
            Err(e)
        }
    }
}

async fn start(mut cfg: api::config::Config, shutdown_signals: ShutdownSignals) -> Result<VmmExit> {
    // Spawn a thread to run the VMM.
    let vmm_client = vmm::start(make_process_ctx(&cfg, shutdown_signals)?).context("start vmm")?;

    // Configure VMM and start API server if `api_sock` provided.
    let mut api_server = None;
    let setup = async {
        configure_vmm(&vmm_client, mem::take(&mut cfg.commands)).await?;
        if let Some(sock) = cfg.dragonball.api_sock.as_ref() {
            let srv = api_server::start(sock, vmm_client.clone()).context("start api server")?;
            api_server = Some(srv);
        }
        anyhow::Ok(())
    };
    if let Err(e) = setup.await {
        vmm_client.send_cmd(api::lifecycle::ShutdownVmm).ok();
        vmm_client
            .join_vmm_thread_async()
            .await
            .context("join vmm thread")?;
        return Err(e.context("set up the VMM"));
    }

    // Wait for the VMM thread to finish.
    let exit = vmm_client
        .join_vmm_thread_async()
        .await
        .context("join vmm thread")?;

    // Gracefully shutdown the API server if it was started.
    if let Some(api_server) = api_server
        && let Err(e) = api_server.graceful_shutdown().await
    {
        error_unlimited!("Error during API server graceful shutdown: {e}");
    }

    Ok(exit)
}

fn make_process_ctx(
    cfg: &api::config::Config,
    shutdown_signals: ShutdownSignals,
) -> Result<ProcessContext> {
    Ok(ProcessContext {
        id: cfg.id().to_owned(),
        version: VERSION.to_owned(),
        kvm_ctx: KvmContext::from_dev_path(cfg.kvm_dev()).context("init kvm context")?,
        update_logger: |cfg| {
            logger_backend::update(logger_backend::Config::from_api(cfg, None)).map_err(Into::into)
        },
        // Last, so that a failure above leaves no signals thread behind.
        signals: shutdown_signals
            .listen()
            .context("listen for shutdown signals")?,
    })
}

async fn configure_vmm(client: &vmm::VmmClient, commands: Vec<api::VmmCommand>) -> Result<()> {
    let auto_start = commands
        .iter()
        .any(|command| matches!(command, api::VmmCommand::SetBoot(_, ())));
    for command in commands {
        let operation = format!("{command:?}");
        let (request, waiter) = command.into_request();
        client.send(request)?;
        waiter
            .await
            .map_err(|error| anyhow::anyhow!("{operation}: {error}"))?;
    }
    if auto_start {
        client
            .call_async(api::lifecycle::StartVm)
            .await?
            .map_err(|error| anyhow::anyhow!("StartVm: {error}"))?;
    }
    Ok(())
}
