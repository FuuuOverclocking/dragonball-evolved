//! Scripted tests of the whole decision layer: plain inputs and times go in, effects come out, and
//! no thread, device or KVM VM is involved.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use api::boot::{BootConfig, SetBoot};
use api::console::{
    AddVirtioConsole, ConsoleConfig, ConsoleDevice, EndpointConfig, SerialConfig, SetConsole,
    SetSerial, VirtioConsoleConfig,
};
use api::disk::{AddDisk, DiskConfig};
use api::instance_info::{GetInstanceInfo, InstanceInfo, VmState};
use api::lifecycle::{
    BuildVm, PauseVm, PowerOffVm, PressPowerButton, ResumeVm, ShutdownVmm, StartVm,
};
use api::live_upgrade::HandoverState;
use api::logger::{LoggerConfig, UpdateLogger};
use api::machine::{SetCpus, SetMemoryMib};
use api::snapshot::{RestoreVm, SaveSnapshot};
use api::{ApiError, ApiErrorKind, ApiResult, RawVmmOp, VmmRequest};
use primitive::{DevFn, FunctionPath, VcpuId};
use proptest::prelude::*;

use crate::lifecycle::facts::{
    Executor, ExitFacts, FaultFact, GuestExitEvent, HostSignal, HostStopTrigger, StopCause,
};
use crate::lifecycle::running::Spawned;
use crate::lifecycle::step::{Effect, Next, Step};
use crate::lifecycle::stopping::STOPPING_TIMEOUT;
use crate::lifecycle::testing::{
    RESET, importing, paused, pausing, running, saving, spawned, stopping, vcpu,
};
use crate::lifecycle::vmm::{Input, MachineInput, Vmm};
use crate::machine::MachineSpecDraft;
use crate::vcpu::{ParkEpoch, SlowReply};

/// The client side of a request: what the VMM has answered.
pub(super) struct Answer(Box<dyn Fn() -> Option<Result<(), ApiErrorKind>>>);

impl Answer {
    /// Takes the answer, asserting that the VMM gave one deliberately.
    fn take(&self) -> Result<(), ApiErrorKind> {
        let answer = (self.0)().expect("the request was not answered");
        assert_ne!(answer, Err(ApiErrorKind::ReplyDropped));
        answer
    }
}

pub(super) fn request<Op, T>(op: Op) -> (VmmRequest, Answer)
where
    Op: RawVmmOp<Response = ApiResult<T>>,
    T: 'static,
{
    let (request, receiver) = op.into_vmm_request();
    let answer = move || {
        let answer = receiver.try_recv().ok()?;
        Some(answer.map(drop).map_err(|error| error.kind()))
    };
    (request, Answer(Box::new(answer)))
}

fn boot() -> BootConfig {
    BootConfig {
        kernel: "/vmlinux".into(),
        cmdline: None,
        initrd: None,
    }
}

fn disk() -> DiskConfig {
    DiskConfig {
        id: "rootfs".into(),
        path: "/rootfs".into(),
        read_only: false,
    }
}

fn serial() -> SerialConfig {
    SerialConfig {
        endpoint: EndpointConfig::Null {},
    }
}

fn virtio_console() -> VirtioConsoleConfig {
    VirtioConsoleConfig {
        id: "main".into(),
        endpoint: EndpointConfig::Null {},
    }
}

fn console() -> ConsoleConfig {
    ConsoleConfig {
        device: ConsoleDevice::Virtio,
        endpoint: EndpointConfig::Stdio {},
    }
}

pub(super) fn save() -> SaveSnapshot {
    SaveSnapshot {
        dir: "/snapshot".into(),
    }
}

fn restore(resume: bool) -> RestoreVm {
    RestoreVm {
        dir: "/snapshot".into(),
        resume,
        disks: vec![],
        serial: None,
        virtio_consoles: vec![],
    }
}

/// What a step did outside the state, in order, as plain data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Done {
    Answered(Result<(), ApiErrorKind>),
    AwaitsPause,
    StartsRestore,
    StartsSave,
    WritesSnapshot,
    AbandonsJob,
    Described(VmState),
    ParkAll(ParkEpoch),
    FreezeClock,
    RunAll,
    ExitAll,
    SlowExitCompleted,
    TornDown { unmapped: bool },
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Continue(Vmm),
    Exit(ExitFacts),
}

impl Outcome {
    pub(super) fn state(self) -> Vmm {
        match self {
            Self::Continue(vmm) => vmm,
            Self::Exit(facts) => panic!("the VMM exited: {facts:?}"),
        }
    }
}

/// Executes `step` as the shell would, except that `built` stands in for building a machine, and
/// that whoever has to wait for something is told at once that it is complete.
fn execute(mut step: Step, now: Instant, built: ApiResult<Spawned>) -> (Outcome, Vec<Done>) {
    let mut built = Some(built);
    let mut done = Vec::new();
    loop {
        done.extend(step.effects.into_iter().map(apply));
        step = match step.next {
            Next::Continue(vmm) => return (Outcome::Continue(vmm), done),
            Next::Exit(facts) => return (Outcome::Exit(facts), done),
            Next::Launch(launch) => launch.finish(now, built.take().expect("one launch per step")),
        };
    }
}

fn apply(effect: Effect) -> Done {
    match effect {
        Effect::Reply(reply, result) => {
            let kind = result.as_ref().copied().map_err(ApiError::kind);
            reply.send(result);
            Done::Answered(kind)
        }
        Effect::AwaitPause(reply) => {
            reply.send(Ok(()));
            Done::AwaitsPause
        }
        Effect::StartRestore(_, reply) => {
            reply.send(Ok(()));
            Done::StartsRestore
        }
        Effect::StartSave(_, reply) => {
            reply.send(Ok(()));
            Done::StartsSave
        }
        Effect::WriteSnapshot => Done::WritesSnapshot,
        Effect::AbandonJob => Done::AbandonsJob,
        Effect::Reject(request, error) => {
            let kind = error.kind();
            request.reject(error);
            Done::Answered(Err(kind))
        }
        Effect::DescribeInstance(reply, state) => {
            reply.send(Ok(InstanceInfo::default()));
            Done::Described(state)
        }
        Effect::UpdateLogger(_, reply) | Effect::PressPowerButton(reply) => {
            reply.send(Ok(()));
            Done::Answered(Ok(()))
        }
        Effect::ParkAll(epoch) => Done::ParkAll(epoch),
        Effect::FreezeClock => Done::FreezeClock,
        Effect::RunAll => Done::RunAll,
        Effect::ExitAll => Done::ExitAll,
        Effect::CompleteSlowExit(reply) => {
            reply.send();
            Done::SlowExitCompleted
        }
        Effect::Teardown(proof) => Done::TornDown {
            unmapped: proof.is_some(),
        },
    }
}

/// Feeds an input that must not launch a machine.
pub(super) fn feed(vmm: Vmm, now: Instant, input: Input) -> (Outcome, Vec<Done>) {
    let unused = Err(ApiError::new(ApiErrorKind::Internal, "no build expected"));
    execute(vmm.on_input(now, input), now, unused)
}

fn feed_machine(vmm: Vmm, now: Instant, input: MachineInput) -> (Outcome, Vec<Done>) {
    feed(vmm, now, Input::Machine(input))
}

fn exited(id: u32) -> MachineInput {
    MachineInput::Exited {
        executor: vcpu(id),
        panicked: false,
    }
}

fn parked(id: u32, epoch: ParkEpoch) -> MachineInput {
    MachineInput::Parked {
        executor: vcpu(id),
        epoch,
    }
}

const POWER_OFF: StopCause = StopCause::Host(HostStopTrigger::PowerOffVm);
const SHUTDOWN: StopCause = StopCause::Host(HostStopTrigger::ShutdownVmm);

fn signal(signal: HostSignal) -> StopCause {
    StopCause::Host(HostStopTrigger::Signal(signal))
}

#[test]
fn every_request_in_every_state_is_admitted_or_refused_as_specified() {
    use ApiErrorKind::{Busy, InvalidState, ShuttingDown, Unsupported};
    type Case = (fn() -> (VmmRequest, Answer), [Result<(), ApiErrorKind>; 7]);

    // Columns: configuring, importing, running, pausing, paused, saving, stopping.
    let edit = [
        Ok(()),
        Err(Busy),
        Err(InvalidState),
        Err(InvalidState),
        Err(InvalidState),
        Err(InvalidState),
        Err(ShuttingDown),
    ];
    // Of a VM that is there, with what to say while it is pausing, paused and being saved.
    let machine = |running, pausing, paused, saving| {
        [
            Err(InvalidState),
            Err(Busy),
            running,
            pausing,
            paused,
            saving,
            Err(ShuttingDown),
        ]
    };
    let table: [Case; 19] = [
        (|| request(GetInstanceInfo), [Ok(()); 7]),
        (
            || request(UpdateLogger(LoggerConfig::default())),
            [Ok(()); 7],
        ),
        (|| request(SetCpus(2)), edit),
        (|| request(SetMemoryMib(256)), edit),
        (|| request(SetBoot(boot())), edit),
        (|| request(AddDisk(disk())), edit),
        (|| request(SetSerial(serial())), edit),
        (|| request(AddVirtioConsole(virtio_console())), edit),
        (|| request(SetConsole(console())), edit),
        (|| request(BuildVm), edit),
        (|| request(StartVm), edit),
        (|| request(restore(false)), edit),
        (|| request(PauseVm), machine(Ok(()), Ok(()), Ok(()), Ok(()))),
        (
            || request(ResumeVm),
            machine(Ok(()), Ok(()), Ok(()), Err(Busy)),
        ),
        (
            || request(save()),
            machine(Err(InvalidState), Err(Busy), Ok(()), Err(Busy)),
        ),
        (
            || request(PressPowerButton),
            machine(
                Ok(()),
                Err(InvalidState),
                Err(InvalidState),
                Err(InvalidState),
            ),
        ),
        (
            || request(PowerOffVm),
            machine(Ok(()), Err(Busy), Ok(()), Err(Busy)),
        ),
        (|| request(ShutdownVmm), [Ok(()); 7]),
        (|| request(HandoverState {}), [Err(Unsupported); 7]),
    ];
    let now = Instant::now();
    let states = [
        Vmm::default(),
        importing(false),
        running(2),
        pausing(2),
        paused(2),
        saving(2),
        stopping(2, now),
    ];
    for (make, expected) in table {
        for (vmm, expected) in states.iter().zip(expected) {
            let (request, answer) = make();
            let case = format!("{request:?} in {:?}", vmm.vm_state());
            let step = vmm.clone().on_input(now, Input::Request(request));
            let (outcome, done) = execute(step, now, Ok(spawned(1)));

            assert_eq!(answer.take(), expected, "{case}");
            if let Err(kind) = expected {
                assert_eq!(outcome, Outcome::Continue(vmm.clone()), "{case}");
                assert_eq!(done, [Done::Answered(Err(kind))], "{case}");
            }
        }
    }
}

#[test]
fn describing_reports_the_current_state() {
    let now = Instant::now();
    for (vmm, state) in [
        (Vmm::default(), VmState::Configuring),
        (importing(false), VmState::Importing),
        (running(1), VmState::Running),
        (pausing(1), VmState::Pausing),
        (paused(1), VmState::Paused),
        (saving(1), VmState::Saving),
        (stopping(1, now), VmState::Stopping),
    ] {
        let (request, _answer) = request(GetInstanceInfo);
        let (outcome, done) = feed(vmm.clone(), now, Input::Request(request));
        assert_eq!(done, [Done::Described(state)]);
        assert_eq!(outcome, Outcome::Continue(vmm));
    }
}

#[test]
fn a_pause_completes_when_the_last_vcpu_has_parked() {
    let now = Instant::now();
    let epoch = ParkEpoch::default().next();
    let (first, _answer) = request(PauseVm);
    let (outcome, done) = feed(running(2), now, Input::Request(first));
    assert_eq!(done, [Done::ParkAll(epoch), Done::AwaitsPause]);
    // Another request waits for the same pause.
    let (second, _answer) = request(PauseVm);
    let (outcome, done) = feed(outcome.state(), now, Input::Request(second));
    assert_eq!(done, [Done::AwaitsPause]);
    assert_eq!(outcome, Outcome::Continue(pausing(2)));

    // A vCPU that reports twice does not stand in for the other.
    let (outcome, _) = feed_machine(outcome.state(), now, parked(1, epoch));
    let (outcome, _) = feed_machine(outcome.state(), now, parked(1, epoch));
    let vmm = outcome.state();
    let Vmm::Pausing(state) = &vmm else {
        panic!("a vCPU has not parked yet: {vmm:?}");
    };
    assert_eq!(*state.pending(), BTreeSet::from([vcpu(0)]));
    let (outcome, done) = feed_machine(vmm, now, parked(0, epoch));
    assert_eq!(
        (outcome, done),
        (Outcome::Continue(paused(2)), vec![Done::FreezeClock])
    );

    let (resume, _answer) = request(ResumeVm);
    let (outcome, done) = feed(paused(2), now, Input::Request(resume));
    assert_eq!(done, [Done::RunAll, Done::Answered(Ok(()))]);
    assert_eq!(outcome.state().vm_state(), VmState::Running);
}

#[test]
fn reports_of_a_pause_that_was_called_off_do_not_count_for_the_next() {
    let now = Instant::now();
    let first = ParkEpoch::default().next();
    let (resume, _answer) = request(ResumeVm);
    let (outcome, done) = feed(pausing(1), now, Input::Request(resume));
    assert_eq!(done, [Done::RunAll, Done::Answered(Ok(()))]);

    let (pause, _answer) = request(PauseVm);
    let (outcome, done) = feed(outcome.state(), now, Input::Request(pause));
    assert_eq!(done, [Done::ParkAll(first.next()), Done::AwaitsPause]);
    let (outcome, _) = feed_machine(outcome.state(), now, parked(0, first));
    let vmm = outcome.state();
    assert_eq!(vmm.vm_state(), VmState::Pausing);
    let (outcome, _) = feed_machine(vmm, now, parked(0, first.next()));
    assert_eq!(outcome.state().vm_state(), VmState::Paused);
}

#[test]
fn a_stop_preempts_a_pause() {
    let now = Instant::now();
    for input in [
        MachineInput::Stop(RESET),
        MachineInput::Exited {
            executor: vcpu(0),
            panicked: true,
        },
    ] {
        let (outcome, done) = feed_machine(pausing(2), now, input);
        assert_eq!(done, [Done::ExitAll]);
        assert_eq!(outcome.state().vm_state(), VmState::Stopping);
    }
}

/// A machine with one vCPU and one worker.
fn running_with_worker(now: Instant) -> (Vmm, Executor) {
    let worker = Executor::Worker(FunctionPath::on_root_bus(DevFn::from_raw(8)));
    let mut machine = spawned(1);
    machine.executors.insert(worker);
    let step = machine.into_live().unwrap().run();
    (execute(step, now, Ok(spawned(1))).0.state(), worker)
}

#[test]
fn stopping_waits_for_a_worker() {
    let now = Instant::now();
    let (vmm, worker) = running_with_worker(now);
    let exited = |executor| MachineInput::Exited {
        executor,
        panicked: false,
    };
    let (outcome, done) = feed_machine(vmm, now, MachineInput::Stop(RESET));
    assert_eq!(done, [Done::ExitAll]);
    let (outcome, done) = feed_machine(outcome.state(), now, exited(vcpu(0)));
    assert_eq!(done, []);
    let (outcome, done) = feed_machine(outcome.state(), now, exited(worker));
    assert_eq!(done, [Done::TornDown { unmapped: true }]);
    assert_eq!(outcome, Outcome::Exit(RESET.into()));
}

#[test]
fn a_pause_waits_for_a_worker_to_park_or_to_be_lost() {
    let now = Instant::now();
    let (running_vmm, worker) = running_with_worker(now);
    let lost = || MachineInput::Exited {
        executor: worker,
        panicked: true,
    };
    let (outcome, _) = feed_machine(running_vmm.clone(), now, lost());
    assert_eq!(outcome, Outcome::Continue(running(1)));

    let epoch = ParkEpoch::default().next();
    let (pause, _answer) = request(PauseVm);
    let (outcome, done) = feed(running_vmm, now, Input::Request(pause));
    assert_eq!(done, [Done::ParkAll(epoch), Done::AwaitsPause]);
    let (outcome, _) = feed_machine(outcome.state(), now, parked(0, epoch));
    let vmm = outcome.state();
    assert_eq!(vmm.vm_state(), VmState::Pausing);

    let (outcome, done) = feed_machine(vmm.clone(), now, lost());
    assert_eq!(
        (outcome, done),
        (Outcome::Continue(paused(1)), vec![Done::FreezeClock])
    );

    let executor = worker;
    let (outcome, done) = feed_machine(vmm, now, MachineInput::Parked { executor, epoch });
    let with_worker = outcome.state();
    assert_eq!(
        (with_worker.vm_state(), done),
        (VmState::Paused, vec![Done::FreezeClock])
    );
    let (outcome, done) = feed_machine(with_worker, now, lost());
    assert_eq!((outcome, done), (Outcome::Continue(paused(1)), vec![]));
}

#[test]
fn a_snapshot_is_written_once_every_vcpu_has_reported() {
    let now = Instant::now();
    let (request, _answer) = request(save());
    let (outcome, done) = feed(paused(2), now, Input::Request(request));
    assert_eq!(done, [Done::StartsSave]);
    let captured = |id| MachineInput::Captured(VcpuId::new(id));
    let (outcome, done) = feed_machine(outcome.state(), now, captured(1));
    assert_eq!(done, []);
    let (outcome, done) = feed_machine(outcome.state(), now, captured(0));
    assert_eq!(done, [Done::WritesSnapshot]);
    let vmm = outcome.state();
    assert_eq!(vmm.vm_state(), VmState::Saving);

    // The VM is paused again, however that went.
    let failed = ApiError::new(ApiErrorKind::Internal, "no space");
    for result in [Ok(()), Err(failed)] {
        let expected = result.as_ref().copied().map_err(ApiError::kind);
        let (sender, answer) = oneshot::channel();
        let reply = sender.into();
        let (outcome, done) = feed(vmm.clone(), now, Input::Saved { reply, result });
        assert_eq!(done, [Done::Answered(expected)]);
        assert_eq!(outcome, Outcome::Continue(paused(2)));
        assert!(answer.try_recv().is_ok());
    }
}

#[test]
fn a_stop_abandons_the_job_in_progress() {
    let now = Instant::now();
    let term = || Input::Signals(BTreeSet::from([HostSignal::Term]));
    let (outcome, done) = feed(importing(true), now, term());
    assert_eq!(outcome, Outcome::Exit(signal(HostSignal::Term).into()));
    assert_eq!(done, [Done::AbandonsJob]);
    // Nobody could do anything with the VM.
    let (outcome, done) = feed(importing(true), now, Input::RequestsClosed);
    assert_eq!(outcome, Outcome::Exit(ExitFacts::default()));
    assert_eq!(done, [Done::AbandonsJob]);

    for input in [term(), Input::Machine(exited(0))] {
        let (outcome, done) = feed(saving(2), now, input);
        assert_eq!(done, [Done::ExitAll, Done::AbandonsJob]);
        // What a vCPU still reports does not matter anymore.
        let vmm = outcome.state();
        let captured = MachineInput::Captured(VcpuId::new(1));
        let (outcome, done) = feed_machine(vmm.clone(), now, captured);
        assert_eq!((outcome, done), (Outcome::Continue(vmm), vec![]));
    }
}

fn restored(vmm: Vmm, built: ApiResult<Spawned>) -> (Outcome, Vec<Done>) {
    let (sender, answer) = oneshot::channel();
    let reply = sender.into();
    let done = feed(vmm, Instant::now(), Input::Restored { reply, built });
    assert!(answer.try_recv().is_ok());
    done
}

#[test]
fn a_restored_vm_is_paused_or_runs() {
    let epoch = ParkEpoch::default().next();
    let (outcome, done) = restored(importing(false), Ok(spawned(2)));
    assert_eq!(done, [Done::ParkAll(epoch), Done::AwaitsPause]);
    assert_eq!(outcome, Outcome::Continue(pausing(2)));

    let (outcome, done) = restored(importing(true), Ok(spawned(2)));
    assert_eq!(done, [Done::RunAll, Done::Answered(Ok(()))]);
    assert_eq!(outcome, Outcome::Continue(running(2)));
}

/// Whether the machine is new or restored makes no difference.
#[test]
fn a_built_vm_is_paused_until_it_is_resumed() {
    let now = Instant::now();
    let epoch = ParkEpoch::default().next();
    let (build, _answer) = request(BuildVm);
    let step = Vmm::default().on_input(now, Input::Request(build));
    let (outcome, done) = execute(step, now, Ok(spawned(2)));
    assert_eq!(done, [Done::ParkAll(epoch), Done::AwaitsPause]);
    assert_eq!(outcome, Outcome::Continue(pausing(2)));

    let (start, _answer) = request(StartVm);
    let step = Vmm::default().on_input(now, Input::Request(start));
    let (outcome, done) = execute(step, now, Ok(spawned(2)));
    assert_eq!(done, [Done::RunAll, Done::Answered(Ok(()))]);
    assert_eq!(outcome, Outcome::Continue(running(2)));
}

#[test]
fn a_vm_that_cannot_be_restored_leaves_no_trace() {
    let error = ApiError::new(ApiErrorKind::InvalidArgument, "no snapshot");
    let failed = Done::Answered(Err(ApiErrorKind::InvalidArgument));
    let (outcome, done) = restored(importing(true), Err(error));
    assert_eq!(
        (outcome, done),
        (Outcome::Continue(Vmm::default()), vec![failed])
    );

    // One with only a part of its vCPUs has to stop.
    let mut machine = spawned(1);
    machine.faults = StopCause::Fault(FaultFact::SpawnFailed(vcpu(1))).into();
    for resume in [false, true] {
        let (outcome, done) = restored(importing(resume), Ok(machine.clone()));
        let failed = Done::Answered(Err(ApiErrorKind::Internal));
        assert_eq!(done, [Done::ExitAll, failed]);
        assert_eq!(outcome.state().vm_state(), VmState::Stopping);
    }
}

#[test]
fn a_vm_that_has_been_configured_cannot_be_restored() {
    let now = Instant::now();
    let (edit, _answer) = request(SetCpus(1));
    let vmm = feed(Vmm::default(), now, Input::Request(edit)).0.state();
    let (restore, _answer) = request(restore(false));
    let (outcome, done) = feed(vmm.clone(), now, Input::Request(restore));
    assert_eq!(outcome, Outcome::Continue(vmm));
    assert_eq!(done, [Done::Answered(Err(ApiErrorKind::InvalidState))]);
}

#[test]
fn failed_start_keeps_every_edit() {
    let now = Instant::now();
    let edits = [
        request(SetCpus(2)),
        request(SetMemoryMib(256)),
        request(SetBoot(boot())),
        request(AddDisk(disk())),
        request(SetSerial(serial())),
        request(AddVirtioConsole(virtio_console())),
        request(SetConsole(console())),
    ];
    let mut vmm = Vmm::default();
    for (request, answer) in edits {
        vmm = feed(vmm, now, Input::Request(request)).0.state();
        assert_eq!(answer.take(), Ok(()));
    }

    let (start, answer) = request(StartVm);
    let failed = Err(ApiError::new(ApiErrorKind::InvalidArgument, "bad kernel"));
    let (outcome, done) = execute(vmm.on_input(now, Input::Request(start)), now, failed);
    let failed = Err(ApiErrorKind::InvalidArgument);
    assert_eq!(done, [Done::Answered(failed)]);
    assert_eq!(answer.take(), failed);

    let Vmm::Configuring(configuring) = outcome.state() else {
        panic!("a failed start must go back to configuring");
    };
    let expected = MachineSpecDraft {
        cpus: Some(2),
        memory_mib: Some(256),
        boot: Some(boot()),
        disks: vec![disk()],
        serial: Some(serial()),
        virtio_consoles: vec![virtio_console()],
        console: Some(console()),
    };
    assert_eq!(configuring.draft(), &expected);
}

#[test]
fn spawn_faults_stop_a_machine_that_started_only_in_part() {
    let now = Instant::now();
    let fault = |id| StopCause::Fault(FaultFact::SpawnFailed(vcpu(id)));
    let start = |executors, faults| {
        let (request, answer) = request(StartVm);
        let step = Vmm::default().on_input(now, Input::Request(request));
        let (outcome, done) = execute(step, now, Ok(Spawned { executors, faults }));
        (outcome, done, answer.take())
    };

    let failed = Err(ApiErrorKind::Internal);

    let (outcome, done, answer) = start(BTreeSet::from([vcpu(0)]), fault(1).into());
    assert_eq!(outcome.state().vm_state(), VmState::Stopping);
    assert_eq!(done, [Done::ExitAll, Done::Answered(failed)]);
    assert_eq!(answer, failed);

    let faults: ExitFacts = [fault(0), fault(1)].into_iter().collect();
    let (outcome, done, answer) = start(BTreeSet::new(), faults.clone());
    assert_eq!(outcome, Outcome::Exit(faults));
    assert_eq!(
        done,
        [Done::TornDown { unmapped: true }, Done::Answered(failed)]
    );
    assert_eq!(answer, failed);
}

#[test]
fn a_vmm_without_a_machine_exits_at_once() {
    let now = Instant::now();
    let signals = BTreeSet::from([HostSignal::Int, HostSignal::Term]);
    let expected = [signal(HostSignal::Int), signal(HostSignal::Term)];
    assert_eq!(
        feed(Vmm::default(), now, Input::Signals(signals)),
        (Outcome::Exit(expected.into_iter().collect()), vec![])
    );
    assert_eq!(
        feed(Vmm::default(), now, Input::RequestsClosed),
        (Outcome::Exit(ExitFacts::default()), vec![])
    );
    // With a machine, the guest keeps running without any client.
    assert_eq!(
        feed(running(1), now, Input::RequestsClosed),
        (Outcome::Continue(running(1)), vec![])
    );
}

#[test]
fn slow_exit_is_answered_after_the_stop_it_causes() {
    let now = Instant::now();
    let slow_exit = |stop| {
        let (reply, receiver) = oneshot::channel();
        let reply = SlowReply::new(reply, vec![0x5a]);
        (MachineInput::SlowExit { stop, reply }, receiver)
    };

    let (input, receiver) = slow_exit(None);
    let (outcome, done) = feed_machine(running(1), now, input);
    assert_eq!(outcome, Outcome::Continue(running(1)));
    assert_eq!(done, [Done::SlowExitCompleted]);
    assert_eq!(receiver.try_recv(), Ok(vec![0x5a]));

    let (input, _receiver) = slow_exit(Some(RESET));
    let (outcome, done) = feed_machine(running(1), now, input);
    assert_eq!(outcome.state().vm_state(), VmState::Stopping);
    assert_eq!(done, [Done::ExitAll, Done::SlowExitCompleted]);

    // A vCPU that has not seen `Exit` yet is still served.
    let (input, receiver) = slow_exit(None);
    let (_, done) = feed_machine(stopping(1, now), now, input);
    assert_eq!(done, [Done::SlowExitCompleted]);
    assert_eq!(receiver.try_recv(), Ok(vec![0x5a]));
}

#[test]
fn stop_causes_merge_and_never_move_the_deadline() {
    let t0 = Instant::now();
    let t1 = t0 + Duration::from_secs(1);
    let (power_off, answer) = request(PowerOffVm);
    let (outcome, done) = feed(running(2), t0, Input::Request(power_off));
    assert_eq!(done, [Done::ExitAll, Done::Answered(Ok(()))]);
    assert_eq!(answer.take(), Ok(()));

    let (shutdown, _answer) = request(ShutdownVmm);
    let mut vmm = outcome.state();
    for input in [
        Input::Signals(BTreeSet::from([HostSignal::Term])),
        Input::Machine(MachineInput::Stop(RESET)),
        Input::Request(shutdown),
        Input::RequestsClosed,
        Input::Machine(exited(0)),
    ] {
        let (outcome, done) = feed(vmm, t1, input);
        assert!(!done.contains(&Done::ExitAll));
        vmm = outcome.state();
        assert_eq!(vmm.deadline(), Some(t0 + STOPPING_TIMEOUT));
    }

    let expected = [POWER_OFF, SHUTDOWN, RESET, signal(HostSignal::Term)];
    assert_eq!(
        feed_machine(vmm, t1, exited(1)),
        (
            Outcome::Exit(expected.into_iter().collect()),
            vec![Done::TornDown { unmapped: true }]
        )
    );
}

#[test]
fn an_executor_exiting_on_its_own_is_a_fault() {
    let now = Instant::now();
    for (panicked, fault) in [
        (false, FaultFact::ExecutorExitedEarly(vcpu(0))),
        (true, FaultFact::ExecutorPanicked(vcpu(0))),
    ] {
        let executor = vcpu(0);
        let input = MachineInput::Exited { executor, panicked };
        let (outcome, done) = feed_machine(running(2), now, input);
        assert_eq!(done, [Done::ExitAll]);
        let (outcome, _) = feed_machine(outcome.state(), now, exited(1));
        assert_eq!(outcome, Outcome::Exit(StopCause::Fault(fault).into()));
    }
}

#[test]
fn stopping_gives_up_only_at_its_deadline() {
    let t0 = Instant::now();
    let deadline = t0 + STOPPING_TIMEOUT;
    let vmm = stopping(1, t0);
    let early = deadline - Duration::from_nanos(1);
    assert_eq!(
        feed(vmm.clone(), early, Input::Deadline),
        (Outcome::Continue(vmm.clone()), vec![])
    );

    let lagging = BTreeSet::from([vcpu(0)]);
    let fault = StopCause::Fault(FaultFact::StoppingTimeout { lagging });
    let expected = || {
        let facts = ExitFacts::from(RESET).with(fault.clone());
        (
            Outcome::Exit(facts),
            vec![Done::TornDown { unmapped: false }],
        )
    };
    assert_eq!(feed(vmm.clone(), deadline, Input::Deadline), expected());
    // Without reports, the pending executor would never be seen to exit.
    assert_eq!(
        feed_machine(vmm, t0, MachineInput::ReportsClosed),
        expected()
    );
}

fn cause_strategy() -> impl Strategy<Value = StopCause> {
    prop_oneof![
        Just(SHUTDOWN),
        Just(POWER_OFF),
        Just(signal(HostSignal::Term)),
        Just(StopCause::Guest(GuestExitEvent::Poweroff)),
        Just(RESET),
        Just(StopCause::Guest(GuestExitEvent::TripleFault)),
        (0u32..4).prop_map(|id| {
            let vcpu = VcpuId::new(id);
            StopCause::Fault(FaultFact::VcpuInternalError { vcpu })
        }),
    ]
}

/// What a machine can report while it converges.
#[derive(Debug, Clone)]
enum Event {
    Stop(StopCause),
    Exited { id: u32, panicked: bool },
}

/// The exit of each of `n` vCPUs and a few stop causes, in any order.
fn shuffled_events(n: u32) -> impl Strategy<Value = Vec<Event>> {
    (
        prop::collection::vec(cause_strategy(), 0..5),
        prop::collection::vec(any::<bool>(), n as usize),
    )
        .prop_flat_map(move |(stops, panicked)| {
            let mut events: Vec<_> = stops.into_iter().map(Event::Stop).collect();
            let exits = (0..n).zip(panicked);
            events.extend(exits.map(|(id, panicked)| Event::Exited { id, panicked }));
            Just(events).prop_shuffle()
        })
}

/// Feeds `events` to a machine of `n` vCPUs. Returns the facts once it exits, how many events it
/// took, and everything it did.
fn converge(
    n: u32,
    events: impl IntoIterator<Item = Event>,
) -> (Option<ExitFacts>, usize, Vec<Done>) {
    let now = Instant::now();
    let mut vmm = running(n);
    let mut all_done = Vec::new();
    let mut fed = 0;
    for event in events {
        let input = match event {
            Event::Stop(cause) => MachineInput::Stop(cause),
            Event::Exited { id, panicked } => MachineInput::Exited {
                executor: vcpu(id),
                panicked,
            },
        };
        let (outcome, done) = feed_machine(vmm, now, input);
        fed += 1;
        all_done.extend(done);
        vmm = match outcome {
            Outcome::Continue(vmm) => vmm,
            Outcome::Exit(facts) => return (Some(facts), fed, all_done),
        };
    }
    (None, fed, all_done)
}

proptest! {
    /// Once stopping, the facts are the union of every cause and panic seen before the last exit.
    #[test]
    fn stopping_converges_to_the_union_of_causes(
        (n, first, events) in (1u32..=4)
            .prop_flat_map(|n| (Just(n), cause_strategy(), shuffled_events(n)))
    ) {
        let trace: Vec<_> = std::iter::once(Event::Stop(first)).chain(events).collect();
        let (facts, fed, _) = converge(n, trace.clone());
        let expected = trace[..fed].iter().filter_map(|event| match event {
            Event::Stop(cause) => Some(cause.clone()),
            Event::Exited { id, panicked: true } => {
                Some(StopCause::Fault(FaultFact::ExecutorPanicked(vcpu(*id))))
            }
            Event::Exited { panicked: false, .. } => None,
        });
        prop_assert_eq!(facts, Some(expected.collect()));
    }

    /// Whatever the order, the machine is told to exit at most once, and it is torn down with its
    /// memory unmapped exactly when the last executor has exited.
    #[test]
    fn machine_is_torn_down_exactly_at_the_last_exit(
        (n, events) in (1u32..=4).prop_flat_map(|n| (Just(n), shuffled_events(n)))
    ) {
        let last_exit = events
            .iter()
            .rposition(|event| matches!(event, Event::Exited { .. }))
            .expect("every vCPU exits");
        let (facts, fed, done) = converge(n, events);
        prop_assert!(facts.is_some());
        prop_assert_eq!(fed, last_exit + 1);
        prop_assert!(done.iter().filter(|done| **done == Done::ExitAll).count() <= 1);
        let unmapped = Done::TornDown { unmapped: true };
        prop_assert_eq!(done.iter().filter(|done| **done == unmapped).count(), 1);
        prop_assert_eq!(done.last(), Some(&unmapped));
    }

    /// Giving up names exactly the executors that have not exited.
    #[test]
    fn timeout_names_the_lagging_executors(
        (n, cause, exits) in (1u32..=4).prop_flat_map(|n| {
            (Just(n), cause_strategy(), prop::sample::subsequence((0..n).collect::<Vec<_>>(), 0..n as usize))
        })
    ) {
        let now = Instant::now();
        let (outcome, _) = feed_machine(running(n), now, MachineInput::Stop(cause));
        let mut vmm = outcome.state();
        for &id in &exits {
            vmm = feed_machine(vmm, now, exited(id)).0.state();
        }
        let (outcome, done) = feed(vmm, now + STOPPING_TIMEOUT, Input::Deadline);
        let Outcome::Exit(facts) = outcome else {
            return Err(TestCaseError::fail("the deadline must end stopping"));
        };
        let lagging = (0..n).filter(|id| !exits.contains(id)).map(vcpu).collect();
        let fault = FaultFact::StoppingTimeout { lagging };
        prop_assert!(facts.faults.contains(&fault));
        prop_assert_eq!(done, vec![Done::TornDown { unmapped: false }]);
    }
}
