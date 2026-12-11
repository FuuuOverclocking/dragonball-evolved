mod arch;
mod chardev;
mod decision;
mod kvm;
#[cfg(test)]
mod lifelab;
mod machine;
#[cfg(test)]
mod memlab;
mod process_ctx;
mod state;
mod vcpu;
mod vmm_server;

use std::sync::{Arc, Mutex};
use std::{mem, thread};

use anyhow::{Context, Result, anyhow};
use api::instance_info::InstanceInfo;
use api::{ApiError, ApiResult, Reply, VmmRequest};
use logger::{error_unlimited, info, info_unlimited, warn_unlimited};
use tokio::sync::mpsc;
// Pre-staged dependency retained in Cargo.lock for offline virtio work.
use virtio_queue as _;

use crate::chardev::{ChardevRx, RawTerminalGuard, StdioClaim};
use crate::decision::exit_facts::{ExitFacts, FaultFact, HostStopTrigger};
use crate::decision::lifecycle::{Admit, OpKind, admit, can_complete_pause, project_api_vm_state};
use crate::decision::spec::{BootSourceSpec, ConsoleEndpointSpec, DiskSpec, VmSpecDraft};
use crate::kvm::KickSignal;
pub use crate::kvm::KvmContext;
use crate::machine::assemble_cold;
pub use crate::process_ctx::ProcessContext;
use crate::state::{Guest, OwnedVmm, Vmm};
use crate::vcpu::{SlowExitReply, VcpuExitOutcome, VcpuMsg};
#[cfg(test)]
use crate::vmm_server::InternalOp;
pub use crate::vmm_server::VmmClient;
use crate::vmm_server::{ApiReplyGuard, VmmServer};

/// Terminal status returned by the `vmm-main` thread.
pub type VmmExitStatus = anyhow::Result<()>;

/// Spawns the single-threaded `vmm-main` event loop and returns a cloneable [`VmmClient`].
pub fn start(ctx: ProcessContext) -> Result<VmmClient> {
    let (tx, rx) = mpsc::unbounded_channel();
    let (shutdown_tx, shutdown_rx) = mpsc::unbounded_channel();
    #[cfg(test)]
    let (internal_tx, internal_rx) = mpsc::unbounded_channel();

    let server = VmmServer::new(
        rx,
        shutdown_rx,
        #[cfg(test)]
        internal_rx,
    );

    let thread_handle = thread::Builder::new()
        .name("vmm-main".into())
        .spawn(move || vmm_main(server, ctx))
        .context("spawn vmm-main thread")?;

    Ok(VmmClient {
        thread_handle: Arc::new(Mutex::new(Some(thread_handle))),
        tx,
        shutdown_tx,
        #[cfg(test)]
        internal_tx,
    })
}

#[cfg(test)]
#[derive(Default)]
struct TestOverrides {
    chardev: Option<crate::chardev::ChardevEndpoint>,
    vcpu0_hold: Option<crate::vcpu::VcpuTestHold>,
}

#[tokio::main(flavor = "local")]
async fn vmm_main(mut server: VmmServer, ctx: ProcessContext) -> VmmExitStatus {
    let kick_signal = KickSignal::install().context("install vCPU kick signal handler")?;
    let mut stdio_claim = Some(StdioClaim::mint());
    let mut terminal_guard: Option<RawTerminalGuard> = None;
    let mut state = Vmm::Configuring(VmSpecDraft::default());
    #[cfg(test)]
    let mut test_overrides = TestOverrides::default();
    info_unlimited!("VMM event loop started (id={}, state=Configuring)", ctx.id);

    loop {
        // Check clean Stopping convergence at the top of each turn before awaiting new events.
        if let Vmm::Stopping(stopping) = &state
            && stopping.all_vcpus_exited()
        {
            let Vmm::Stopping(stopping) = mem::replace(&mut state, Vmm::Importing) else {
                unreachable!()
            };
            let (facts, replies) = stopping.finish_clean().await;
            drop(terminal_guard.take());
            return finalize_exit(facts, replies);
        }

        enum Event {
            Shutdown(Option<Reply<ApiResult<()>>>),
            Vcpu(Option<VcpuMsg>),
            StoppingTimeout,
            Request(Option<VmmRequest>),
            #[cfg(test)]
            Internal(Option<InternalOp>),
            Chardev(ChardevRx),
        }

        let event = {
            let stopping_deadline = match &state {
                Vmm::Stopping(stopping) => stopping.deadline,
                _ => None,
            };
            let has_vcpu_rx = matches!(state, Vmm::Owned(_) | Vmm::Stopping(_) | Vmm::ErrorHeld(_));
            let poll_chardev = matches!(
                &state,
                Vmm::Owned(owned)
                    if matches!(owned.guest, Guest::Running(_))
                        && owned.machine.can_accept_chardev_rx()
            );

            let deadline_fut = async {
                match stopping_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            };

            let shutdown_rx = &mut server.shutdown_rx;
            let req_rx = &mut server.rx;
            #[cfg(test)]
            let internal_rx = &mut server.internal_rx;

            tokio::select! {
                biased;

                shutdown = shutdown_rx.recv() => Event::Shutdown(shutdown),

                _ = deadline_fut, if stopping_deadline.is_some() => Event::StoppingTimeout,

                inner = poll_state_events(&mut state, has_vcpu_rx, poll_chardev), if has_vcpu_rx => {
                    match inner {
                        StateEvent::Vcpu(msg) => Event::Vcpu(msg),
                        StateEvent::Chardev(rx) => Event::Chardev(rx),
                    }
                }

                ctrl = poll_control_events(
                    req_rx,
                    #[cfg(test)]
                    internal_rx,
                ) => match ctrl {
                    ControlEvent::Request(req) => Event::Request(req),
                    #[cfg(test)]
                    ControlEvent::Internal(op) => Event::Internal(op),
                },
            }
        };

        match event {
            Event::Shutdown(Some(reply)) => {
                let guard = ApiReplyGuard::new(reply);
                match admit(state.summary(), OpKind::ShutdownVmm) {
                    Ok(Admit::ExitImmediately) => {
                        info_unlimited!("Shutdown requested before VM build; exiting immediately");
                        guard.send(Ok(()));
                        drop(terminal_guard.take());
                        return Ok(());
                    }
                    Ok(Admit::PreemptToStop) => {
                        info_unlimited!("Shutdown requested; transitioning to Stopping");
                        let trigger =
                            ExitFacts::with_host_trigger(HostStopTrigger::ShutdownRequested);
                        state = transition_to_stopping(state, trigger, vec![guard]);
                    }
                    Ok(_) | Err(_) => unreachable!("ShutdownVmm is admitted in every state"),
                }
            }
            Event::Shutdown(None) => {
                // All clients dropped: exit cleanly if still configuring, else run Stopping.
                match state {
                    Vmm::Configuring(_) | Vmm::Importing => {
                        drop(terminal_guard.take());
                        return Ok(());
                    }
                    other => {
                        info_unlimited!("All VMM clients disconnected; transitioning to Stopping");
                        let trigger =
                            ExitFacts::with_host_trigger(HostStopTrigger::ShutdownRequested);
                        state = transition_to_stopping(other, trigger, Vec::new());
                    }
                }
            }
            Event::StoppingTimeout => {
                if let Vmm::Stopping(mut stopping) = mem::replace(&mut state, Vmm::Importing) {
                    stopping
                        .facts
                        .merge(ExitFacts::with_fault(FaultFact::StoppingTimeout));
                    let (facts, replies) = stopping.finish_timeout();
                    // Always restore host terminal mode even when HostMemory/KvmVm are leaked.
                    drop(terminal_guard.take());
                    return finalize_exit(facts, replies);
                }
            }
            Event::Vcpu(Some(msg)) => {
                handle_vcpu_msg(&mut state, msg);
            }
            Event::Vcpu(None) => {
                // All vCPU message senders dropped while not yet observed via `Exited`.
                if let Vmm::Stopping(stopping) = &mut state {
                    for vcpu in stopping.vcpus.values_mut() {
                        vcpu.mark_exited_and_join();
                    }
                }
            }
            Event::Chardev(rx) => {
                if let Vmm::Owned(owned) = &mut state
                    && matches!(owned.guest, Guest::Running(_))
                {
                    owned.machine.handle_chardev_rx(rx);
                }
            }
            Event::Request(Some(request)) => {
                handle_vmm_request(
                    &mut state,
                    request,
                    &ctx,
                    kick_signal,
                    &mut stdio_claim,
                    &mut terminal_guard,
                    #[cfg(test)]
                    &mut test_overrides,
                );
            }
            Event::Request(None) => {
                // Regular request channel closed; wait for shutdown channel or active VM exit.
                if matches!(state, Vmm::Configuring(_) | Vmm::Importing) {
                    drop(terminal_guard.take());
                    return Ok(());
                }
            }
            #[cfg(test)]
            Event::Internal(Some(op)) => {
                handle_internal_op(&mut state, op, &mut test_overrides);
            }
            #[cfg(test)]
            Event::Internal(None) => {}
        }
    }
}

enum ControlEvent {
    Request(Option<VmmRequest>),
    #[cfg(test)]
    Internal(Option<InternalOp>),
}

#[cfg(test)]
async fn poll_control_events(
    req_rx: &mut mpsc::UnboundedReceiver<VmmRequest>,
    internal_rx: &mut mpsc::UnboundedReceiver<InternalOp>,
) -> ControlEvent {
    tokio::select! {
        biased;
        req = req_rx.recv() => ControlEvent::Request(req),
        op = internal_rx.recv() => ControlEvent::Internal(op),
    }
}

#[cfg(not(test))]
async fn poll_control_events(req_rx: &mut mpsc::UnboundedReceiver<VmmRequest>) -> ControlEvent {
    ControlEvent::Request(req_rx.recv().await)
}

enum StateEvent {
    Vcpu(Option<VcpuMsg>),
    Chardev(ChardevRx),
}

async fn poll_state_events(state: &mut Vmm, has_vcpu_rx: bool, poll_chardev: bool) -> StateEvent {
    if !has_vcpu_rx {
        return std::future::pending().await;
    }
    match state {
        Vmm::Owned(owned) => {
            if poll_chardev {
                let vcpu_rx = &mut owned.vcpu_msg_rx;
                let chardev = &mut owned.machine.chardev;
                tokio::select! {
                    biased;
                    msg = vcpu_rx.recv() => StateEvent::Vcpu(msg),
                    rx = chardev.recv_rx() => match rx {
                        Some(rx) => StateEvent::Chardev(rx),
                        None => StateEvent::Vcpu(vcpu_rx.recv().await),
                    },
                }
            } else {
                StateEvent::Vcpu(owned.vcpu_msg_rx.recv().await)
            }
        }
        Vmm::Stopping(stopping) => StateEvent::Vcpu(stopping.vcpu_msg_rx.recv().await),
        Vmm::ErrorHeld(held) => StateEvent::Vcpu(held.vcpu_msg_rx.recv().await),
        Vmm::Configuring(_) | Vmm::Importing => std::future::pending().await,
    }
}

fn transition_to_stopping(
    state: Vmm,
    facts: ExitFacts,
    mut replies: Vec<ApiReplyGuard<()>>,
) -> Vmm {
    match state {
        Vmm::Owned(owned) => Vmm::Stopping(Box::new(owned.into_stopping(facts, replies))),
        Vmm::Stopping(mut stopping) => {
            stopping.facts.merge(facts);
            stopping.shutdown_replies.append(&mut replies);
            Vmm::Stopping(stopping)
        }
        Vmm::ErrorHeld(held) => Vmm::Stopping(Box::new(held.into_stopping(facts, replies))),
        Vmm::Configuring(_) | Vmm::Importing => unreachable!("handled by ExitImmediately"),
    }
}

fn handle_vcpu_msg(state: &mut Vmm, msg: VcpuMsg) {
    match msg {
        VcpuMsg::SlowExit { id, kind } => match state {
            Vmm::Owned(owned) => {
                let action = owned.machine.handle_slow_exit(kind);
                if let Some(guest_event) = action.guest_exit {
                    info!(
                        "Guest requested exit ({guest_event:?}) on vCPU {}; transitioning to Stopping",
                        id.raw()
                    );
                    // Reply `AbortForStop` to the triggering vCPU and transition to `Stopping`.
                    if let Some(vcpu) = owned.vcpus.get(&id) {
                        vcpu.reply_slow_exit(SlowExitReply::AbortForStop);
                    }
                    let owned_state = mem::replace(state, Vmm::Importing);
                    *state = transition_to_stopping(
                        owned_state,
                        ExitFacts::with_guest_event(guest_event),
                        Vec::new(),
                    );
                } else if let Some(vcpu) = owned.vcpus.get(&id) {
                    vcpu.reply_slow_exit(SlowExitReply::Continue(action.reply_bytes));
                }
            }
            Vmm::Stopping(stopping) => {
                if let Some(vcpu) = stopping.vcpus.get(&id) {
                    vcpu.reply_slow_exit(SlowExitReply::AbortForStop);
                }
            }
            Vmm::ErrorHeld(held) => {
                if let Some(vcpu) = held.vcpus.get(&id) {
                    vcpu.reply_slow_exit(SlowExitReply::Continue([0xff; 8]));
                }
            }
            Vmm::Configuring(_) | Vmm::Importing => {}
        },
        VcpuMsg::Parked { id, frozen } => {
            if let Vmm::Owned(owned) = state
                && let Guest::Busy(busy) = &mut owned.guest
            {
                busy.parked_vcpus.insert(id, *frozen);
                let all_parked = owned
                    .vcpus
                    .keys()
                    .all(|vcpu_id| busy.parked_vcpus.contains_key(vcpu_id));
                if can_complete_pause(all_parked, true, owned.pending_retires) {
                    match owned.complete_pause() {
                        Ok(reply) => {
                            if let Some(reply) = reply {
                                reply.send(Ok(()));
                            }
                        }
                        Err(err) => {
                            let fault = ExitFacts::with_fault(FaultFact::InternalFault(format!(
                                "Stage 2 freeze failed: {err}"
                            )));
                            let error_hold = owned.error_hold;
                            let prev = mem::replace(state, Vmm::Importing);
                            if fault.should_error_hold(error_hold) {
                                warn_unlimited!(
                                    "Entering ErrorHeld state to preserve fault scene: {fault}"
                                );
                                if let Vmm::Owned(owned) = prev {
                                    *state = Vmm::ErrorHeld(Box::new(owned.into_error_held(fault)));
                                }
                            } else {
                                *state = transition_to_stopping(prev, fault, Vec::new());
                            }
                        }
                    }
                }
            }
        }
        VcpuMsg::Exited { id, outcome } => {
            let guest_event = match &outcome {
                VcpuExitOutcome::GuestEvent(ev) => Some(*ev),
                _ => None,
            };
            let new_facts = match outcome {
                VcpuExitOutcome::CleanStop => ExitFacts::default(),
                VcpuExitOutcome::GuestEvent(ev) => ExitFacts::with_guest_event(ev),
                VcpuExitOutcome::Fault(message) => {
                    ExitFacts::with_fault(FaultFact::VcpuRunError { vcpu: id, message })
                }
            };

            match state {
                Vmm::Owned(owned) => {
                    if let Some(vcpu) = owned.vcpus.get_mut(&id) {
                        vcpu.mark_exited_and_join();
                    }
                    let error_hold = owned.error_hold;
                    let prev = mem::replace(state, Vmm::Importing);
                    if new_facts.should_error_hold(error_hold) {
                        warn_unlimited!(
                            "Entering ErrorHeld state to preserve fault scene: {new_facts}"
                        );
                        if let Vmm::Owned(owned) = prev {
                            *state = Vmm::ErrorHeld(Box::new(owned.into_error_held(new_facts)));
                        }
                    } else {
                        if let Some(ev) = guest_event {
                            info!(
                                "vCPU {} exited with guest event {ev:?}; transitioning to Stopping",
                                id.raw()
                            );
                        }
                        *state = transition_to_stopping(prev, new_facts, Vec::new());
                    }
                }
                Vmm::Stopping(stopping) => {
                    stopping.facts.merge(new_facts);
                    if let Some(vcpu) = stopping.vcpus.get_mut(&id) {
                        vcpu.mark_exited_and_join();
                    }
                }
                Vmm::ErrorHeld(held) => {
                    held.facts.merge(new_facts);
                    if let Some(vcpu) = held.vcpus.get_mut(&id) {
                        vcpu.mark_exited_and_join();
                    }
                }
                Vmm::Configuring(_) | Vmm::Importing => {}
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_vmm_request(
    state: &mut Vmm,
    request: VmmRequest,
    ctx: &ProcessContext,
    kick_signal: KickSignal,
    stdio_claim: &mut Option<StdioClaim>,
    terminal_guard: &mut Option<RawTerminalGuard>,
    #[cfg(test)] test_overrides: &mut TestOverrides,
) {
    match request {
        api::VmmOp::GetInstanceInfo(_, reply) => {
            let Ok(Admit::QueryInfo) = admit(state.summary(), OpKind::GetInstanceInfo) else {
                unreachable!("GetInstanceInfo is admitted in every state");
            };
            let info = InstanceInfo {
                id: ctx.id.clone(),
                version: ctx.version.clone(),
                state: project_api_vm_state(state.summary()),
            };
            reply.send(info);
        }
        api::VmmOp::UpdateLogger(cfg, reply) => {
            let guard = ApiReplyGuard::new(reply);
            let Ok(Admit::ApplyLogger) = admit(state.summary(), OpKind::UpdateLogger) else {
                unreachable!("UpdateLogger is admitted in every state");
            };
            match (ctx.update_logger)(cfg.0) {
                Ok(()) => guard.send(Ok(())),
                Err(err) => guard.send(Err(ApiError::msg(err.to_string()))),
            }
        }
        api::VmmOp::SetCpus(req, reply) => {
            apply_config_edit(state, reply, |draft| draft.with_cpus(req.0));
        }
        api::VmmOp::SetMemoryMib(req, reply) => {
            apply_config_edit(state, reply, |draft| draft.with_memory_mib(req.0));
        }
        api::VmmOp::SetConsole(req, reply) => {
            apply_config_edit(state, reply, |draft| {
                draft.with_serial(ConsoleEndpointSpec::from_api(req.0))
            });
        }
        api::VmmOp::SetBoot(req, reply) => {
            apply_config_edit(state, reply, |draft| {
                draft.with_boot(BootSourceSpec::from_api(req.0))
            });
        }
        api::VmmOp::AddDisk(req, reply) => {
            apply_config_edit(state, reply, |draft| {
                draft.with_added_disk(DiskSpec::from_api(req.0))
            });
        }
        api::VmmOp::Build(_, reply) => {
            let guard = ApiReplyGuard::new(reply);
            match admit(state.summary(), OpKind::Build) {
                Ok(Admit::BuildPaused) => {
                    let result = build_from_configuring(
                        state,
                        ctx,
                        kick_signal,
                        stdio_claim,
                        terminal_guard,
                        false,
                        #[cfg(test)]
                        test_overrides,
                    );
                    guard.send(result);
                }
                Err(reason) => guard.send(Err(ApiError::from(reason))),
                Ok(_) => unreachable!("admit(Build) only yields BuildPaused"),
            }
        }
        api::VmmOp::Start(_, reply) => {
            let guard = ApiReplyGuard::new(reply);
            match admit(state.summary(), OpKind::Start) {
                Ok(Admit::BuildAndStart) => {
                    let result = build_from_configuring(
                        state,
                        ctx,
                        kick_signal,
                        stdio_claim,
                        terminal_guard,
                        true,
                        #[cfg(test)]
                        test_overrides,
                    );
                    guard.send(result);
                }
                Ok(Admit::StartOrResume) => {
                    let Vmm::Owned(owned) = state else {
                        unreachable!()
                    };
                    match owned.resume_from_paused() {
                        Ok(()) => guard.send(Ok(())),
                        Err(err) => guard.send(Err(ApiError::from(err))),
                    }
                }
                Err(reason) => guard.send(Err(ApiError::from(reason))),
                Ok(_) => unreachable!("admit(Start) only yields BuildAndStart or StartOrResume"),
            }
        }
        api::VmmOp::HandoverState(_, reply) => {
            let guard = ApiReplyGuard::new(reply);
            let Err(reason) = admit(state.summary(), OpKind::HandoverState) else {
                unreachable!("HandoverState is currently unsupported")
            };
            guard.send(Err(ApiError::from(reason)));
        }
        api::VmmOp::ShutdownVmm(_, reply) => {
            // ShutdownVmm normally arrives on the dedicated priority lane; handle defensively.
            let guard = ApiReplyGuard::new(reply);
            let trigger = ExitFacts::with_host_trigger(HostStopTrigger::ShutdownRequested);
            if matches!(state, Vmm::Configuring(_) | Vmm::Importing) {
                guard.send(Ok(()));
            } else {
                let prev = mem::replace(state, Vmm::Importing);
                *state = transition_to_stopping(prev, trigger, vec![guard]);
            }
        }
    }
}

fn apply_config_edit(
    state: &mut Vmm,
    reply: Reply<ApiResult<()>>,
    edit: impl FnOnce(&VmSpecDraft) -> Result<VmSpecDraft, crate::decision::spec::SpecError>,
) {
    let guard = ApiReplyGuard::new(reply);
    match admit(state.summary(), OpKind::EditConfig) {
        Ok(Admit::ApplyConfig) => {
            let Vmm::Configuring(draft) = state else {
                unreachable!()
            };
            match edit(draft) {
                Ok(next) => {
                    *draft = next;
                    guard.send(Ok(()));
                }
                Err(err) => guard.send(Err(ApiError::from(err))),
            }
        }
        Err(reason) => guard.send(Err(ApiError::from(reason))),
        Ok(_) => unreachable!("admit(EditConfig) only yields ApplyConfig"),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_from_configuring(
    state: &mut Vmm,
    ctx: &ProcessContext,
    kick_signal: KickSignal,
    stdio_claim: &mut Option<StdioClaim>,
    terminal_guard: &mut Option<RawTerminalGuard>,
    auto_resume: bool,
    #[cfg(test)] test_overrides: &mut TestOverrides,
) -> ApiResult<()> {
    let Vmm::Configuring(draft) = state else {
        unreachable!("build_from_configuring called outside Configuring")
    };
    let validated = draft.validate().map_err(ApiError::from)?;

    let mut assembled = assemble_cold(
        &ctx.kvm_ctx,
        kick_signal,
        &validated,
        stdio_claim,
        #[cfg(test)]
        &mut test_overrides.chardev,
        #[cfg(test)]
        &mut test_overrides.vcpu0_hold,
    )
    .map_err(ApiError::from)?;

    let guard = assembled.terminal_guard.take();
    let mut owned =
        OwnedVmm::from_assembled(assembled, validated.error_hold, validated.stopping_timeout);

    if auto_resume && let Err(err) = owned.resume_from_paused() {
        owned.rollback_parked(stdio_claim);
        drop(guard);
        return Err(ApiError::from(err));
    }

    *terminal_guard = guard;
    *state = Vmm::Owned(Box::new(owned));
    if !auto_resume {
        info_unlimited!("VM built and parked in Built state");
    }
    Ok(())
}

#[cfg(test)]
fn handle_internal_op(state: &mut Vmm, op: InternalOp, test_overrides: &mut TestOverrides) {
    match op {
        InternalOp::Pause(guard) => match admit(state.summary(), OpKind::Pause) {
            Ok(Admit::BeginPause) => {
                let Vmm::Owned(owned) = state else {
                    unreachable!()
                };
                owned.begin_pause(Some(guard));
            }
            Ok(Admit::Noop) => guard.send(Ok(())),
            Err(reason) => guard.send(Err(ApiError::from(reason))),
            Ok(_) => unreachable!(),
        },
        InternalOp::Resume(guard) => match admit(state.summary(), OpKind::Resume) {
            Ok(Admit::StartOrResume) => {
                let Vmm::Owned(owned) = state else {
                    unreachable!()
                };
                match owned.resume_from_paused() {
                    Ok(()) => guard.send(Ok(())),
                    Err(err) => guard.send(Err(ApiError::from(err))),
                }
            }
            Ok(Admit::Noop) => guard.send(Ok(())),
            Err(reason) => guard.send(Err(ApiError::from(reason))),
            Ok(_) => unreachable!(),
        },
        InternalOp::InspectFrozenState(reply) => {
            let frozen = match state {
                Vmm::Owned(owned) => match &owned.guest {
                    Guest::Paused(paused) => Some(Box::new(paused.frozen.clone())),
                    _ => None,
                },
                _ => None,
            };
            let _ = reply.send(frozen);
        }
        InternalOp::InspectHostBase(reply) => {
            let base = match state {
                Vmm::Owned(owned) => Some(owned.host_memory.reservation_base().as_ptr() as usize),
                Vmm::Stopping(stopping) => {
                    Some(stopping.host_memory.reservation_base().as_ptr() as usize)
                }
                Vmm::ErrorHeld(held) => Some(held.host_memory.reservation_base().as_ptr() as usize),
                Vmm::Configuring(_) | Vmm::Importing => None,
            };
            let _ = reply.send(base);
        }
        InternalOp::ConfigureTestHarness {
            chardev,
            error_hold,
            stopping_timeout,
            vcpu0_hold,
            reply,
        } => {
            if let Some(ep) = chardev {
                test_overrides.chardev = Some(ep);
            }
            if let Some(hold) = vcpu0_hold {
                test_overrides.vcpu0_hold = Some(hold);
            }
            if let Vmm::Configuring(draft) = state {
                if let Some(eh) = error_hold {
                    draft.error_hold = eh;
                }
                if let Some(st) = stopping_timeout {
                    draft.stopping_timeout = st;
                }
            }
            let _ = reply.send(());
        }
    }
}

fn finalize_exit(facts: ExitFacts, replies: Vec<ApiReplyGuard<()>>) -> VmmExitStatus {
    for reply in replies {
        reply.send(Ok(()));
    }
    match facts.derive_exit_result() {
        Ok(()) => {
            info_unlimited!("VMM exited cleanly: {facts}");
            Ok(())
        }
        Err(msg) => {
            error_unlimited!("{msg}");
            Err(anyhow!("{msg}"))
        }
    }
}
