//! Explores every order in which a small machine's inputs can reach the decision layer.
//!
//! The decision layer is the real one, and so is [`custody`], which decides what happens to a
//! device. The threads around them are a model of `vcpu::thread` and `worker` that takes the same
//! steps as `docs/specs/lifecycle/QuiesceAndStop.tla`, so this checks the code against the
//! invariants that TLC checks on the protocol. C1 to C17 are their numbers in
//! `docs/drafts/lifecycle-concurrency.md`.
//!
//! A [`Budget`] limits what clients, the guest and faults do, which keeps the number of states
//! finite. Within it, everything happens in every possible order.
//!
//! When a `PauseVm` that waits is answered (the rest of C9, and C11) is up to
//! [`crate::pause_waiters`], which has tests of its own. What it needs from here is that nobody
//! starts to wait unless the VMM is pausing, and that pausing always ends.

use std::collections::{BTreeSet, HashSet, VecDeque};
use std::thread;
use std::time::Instant;

use api::ApiErrorKind;
use api::instance_info::VmState;
use api::lifecycle::{PauseVm, PowerOffVm, ResumeVm, ShutdownVmm};
use primitive::{DevFn, FunctionPath, VcpuId};

use crate::devices::custody::{self, Demand, Holder, Move};
use crate::lifecycle::facts::{Executor, ExitFacts};
use crate::lifecycle::running::Spawned;
use crate::lifecycle::step::Next;
use crate::lifecycle::testing::{self, RESET, vcpu};
use crate::lifecycle::tests::{Done, Outcome, feed, request, save};
use crate::lifecycle::vmm::{Input, MachineInput, Vmm};
use crate::vcpu::{ParkEpoch, RunTarget, SlowReply};

/// Where a vCPU thread is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cpu {
    InGuest,
    /// Waits for the answer to a slow exit.
    SlowExit,
    Parked(ParkEpoch),
    /// Reported that the guest stopped, and waits to be told to exit.
    Held,
    Exited,
}

/// What a vCPU thread has reported. The reports of one vCPU arrive in order.
#[derive(Debug, Clone, Copy)]
enum Report {
    SlowExit(Access),
    Parked(ParkEpoch),
    Captured,
    Stop,
    Exited { panicked: bool },
}

/// How far the shell is with saving the machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SaveJob {
    /// Waits for the vCPUs.
    Capturing,
    /// In the background, or there was nothing to write.
    Writing,
}

/// What the access of a slow exit does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Access {
    Nothing,
    StopVm,
    /// The driver starts the device, or resets it.
    StartDevice,
    ResetDevice,
}

/// Where a worker thread is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerAt {
    /// Without the core.
    Idle,
    /// With the core.
    Serving,
    /// Exited after a flush.
    Flushed,
    Panicked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    Activate,
    Return,
    Exit { with_backend: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerReport {
    Failed,
    Returned,
    Exited { panicked: bool },
}

/// A device: what `VirtioDevice` knows, and its worker.
#[derive(Debug, Clone)]
struct Device {
    holder: Holder<(), ()>,
    demand: Demand,
    worker: WorkerAt,
    commands: VecDeque<Command>,
    reports: VecDeque<WorkerReport>,
    /// The round of parking to tell the decision layer about, like `RunningMachine::ready`.
    ready: Option<ParkEpoch>,
}

impl Device {
    /// Makes the moves that are due, like `VirtioDevice::settle`.
    fn settle(&mut self, target: RunTarget) {
        while let Some(next) = custody::next_move(target, &self.holder, self.demand) {
            let (holder, command) = match (next, self.holder) {
                (Move::Lend, Holder::Core(())) => (Holder::Lent, Some(Command::Activate)),
                (Move::Recall, Holder::Lent) => (Holder::Recalled, Some(Command::Return)),
                (Move::TakeApart, Holder::Core(())) => (Holder::Backend(()), None),
                (Move::FinishReset, holder) => {
                    self.demand = Demand::Nothing;
                    (holder, None)
                }
                (Move::Dismiss, holder) => {
                    let with_backend = matches!(holder, Holder::Backend(()) | Holder::Core(()));
                    (Holder::Dismissed, Some(Command::Exit { with_backend }))
                }
                other => panic!("{other:?}"),
            };
            self.holder = holder;
            self.commands.extend(command);
        }
    }

    fn parked(&self, target: RunTarget) -> Option<ParkEpoch> {
        match target {
            RunTarget::Park(epoch) if self.holder.is_home() => Some(epoch),
            _ => None,
        }
    }

    fn access(&mut self, access: Access, target: RunTarget) {
        match access {
            Access::StartDevice if self.demand == Demand::Nothing => {
                // Fails if the backend is gone.
                if self.holder == Holder::Backend(()) {
                    self.holder = Holder::Core(());
                    self.demand = Demand::Service;
                }
            }
            Access::ResetDevice => self.demand = Demand::Reset,
            Access::StartDevice | Access::Nothing | Access::StopVm => {}
        }
        self.settle(target);
    }

    fn is_alive(&self) -> bool {
        matches!(self.worker, WorkerAt::Idle | WorkerAt::Serving)
    }

    /// The worker follows its next command.
    fn obey(&mut self) {
        // C17: each command makes sense to the worker that reads it.
        self.worker = match (self.worker, self.commands.pop_front().unwrap()) {
            (WorkerAt::Idle, Command::Activate) => WorkerAt::Serving,
            (WorkerAt::Serving, Command::Return) => {
                self.reports.push_back(WorkerReport::Returned);
                WorkerAt::Idle
            }
            (WorkerAt::Idle, Command::Exit { with_backend: true })
            | (
                WorkerAt::Serving,
                Command::Exit {
                    with_backend: false,
                },
            ) => {
                let panicked = false;
                self.reports.push_back(WorkerReport::Exited { panicked });
                WorkerAt::Flushed
            }
            other => panic!("{other:?}"),
        };
    }

    /// C4: nobody uses guest memory for the device, and nothing is on its way.
    fn assert_parked(&self) {
        assert!(self.holder.is_home(), "{self:?}");
        match self.worker {
            WorkerAt::Idle => assert!(self.commands.is_empty() && self.reports.is_empty()),
            WorkerAt::Panicked => {
                let exited = WorkerReport::Exited { panicked: true };
                assert!(self.reports.iter().all(|report| *report == exited));
            }
            WorkerAt::Serving | WorkerAt::Flushed => panic!("{self:?}"),
        }
    }
}

/// How often each thing that need not happen at all may still happen.
#[derive(Debug, Clone, Copy)]
struct Budget {
    pauses: u32,
    resumes: u32,
    power_offs: u32,
    shutdowns: u32,
    saves: u32,
    slow_exits: u32,
    /// Slow exits that stop the VM, other guest stops, and panics of vCPUs.
    stops: u32,
    /// Slow exits that start or reset the device.
    device_accesses: u32,
    /// Failures of the device and panics of its worker.
    device_faults: u32,
}

#[derive(Debug, Clone, Copy)]
enum Action {
    Pause,
    Resume,
    PowerOff,
    Shutdown,
    Save {
        /// The shell finds at once that it cannot.
        fails: bool,
    },
    /// The snapshot is written, or not.
    FinishSave,
    /// Stopping has taken too long.
    Expire,
    SlowExit {
        cpu: usize,
        access: Access,
    },
    Stop {
        cpu: usize,
    },
    Panic {
        cpu: usize,
    },
    /// A vCPU looks at its target and follows it.
    Follow {
        cpu: usize,
    },
    /// `vmm-main` reads the oldest report of a vCPU.
    Read {
        cpu: usize,
    },
    /// The worker follows its oldest command.
    Obey,
    ReadWorker,
    /// `vmm-main` takes note that the device had nothing to give up.
    TakeReady,
    FailDevice,
    PanicWorker,
}

fn worker() -> Executor {
    Executor::Worker(FunctionPath::on_root_bus(DevFn::from_raw(8)))
}

/// Everything the future depends on.
#[derive(Debug, Clone)]
struct World {
    vmm: Vmm,
    now: Instant,
    target: RunTarget,
    cpus: Vec<Cpu>,
    reports: Vec<VecDeque<Report>>,
    /// The vCPUs that were asked for their state and have not looked yet.
    asked: Vec<bool>,
    save: Option<SaveJob>,
    device: Option<Device>,
    clock_frozen: bool,
    budget: Budget,
}

/// What `vmm-main` did with an input.
struct Decision {
    /// `None` once the VMM has exited.
    world: Option<World>,
    before: VmState,
    after: Option<VmState>,
    /// What was done about the request, if the input was one.
    reply: Option<Done>,
}

/// Prints how the exploration got to a state in which a check fails.
struct ShowOnPanic<'a>(&'a [Action]);

impl Drop for ShowOnPanic<'_> {
    fn drop(&mut self) {
        if thread::panicking() {
            eprintln!("after {:#?}", self.0);
        }
    }
}

impl World {
    fn new(vcpus: usize, budget: Budget) -> Self {
        Self {
            vmm: testing::running(vcpus as u32),
            now: Instant::now(),
            target: RunTarget::default(),
            cpus: vec![Cpu::InGuest; vcpus],
            reports: vec![VecDeque::new(); vcpus],
            asked: vec![false; vcpus],
            save: None,
            device: None,
            clock_frozen: false,
            budget,
        }
    }

    /// With one device, which its driver has not started yet.
    fn with_device(vcpus: usize, budget: Budget) -> Self {
        let mut spawned: Spawned = testing::spawned(vcpus as u32);
        spawned.executors.insert(worker());
        let now = Instant::now();
        let Next::Continue(vmm) = spawned.into_live().unwrap().run().next else {
            panic!("the machine started without faults");
        };
        let device = Device {
            holder: Holder::Backend(()),
            demand: Demand::Nothing,
            worker: WorkerAt::Idle,
            commands: VecDeque::new(),
            reports: VecDeque::new(),
            ready: None,
        };
        Self {
            vmm,
            now,
            device: Some(device),
            ..Self::new(vcpus, budget)
        }
    }

    /// The first `count` vCPUs were fast enough to report that they stand still, as all do until a
    /// new machine is told to run, which it just was.
    fn with_held(mut self, count: usize) -> Self {
        let epoch = ParkEpoch::default();
        for cpu in 0..count {
            self = self.report(cpu, Report::Parked(epoch), Cpu::Parked(epoch));
        }
        self
    }

    /// What has to happen sooner or later for as long as it can.
    fn due(&self) -> Vec<Action> {
        let mut actions = Vec::new();
        if self.save == Some(SaveJob::Writing) {
            actions.push(Action::FinishSave);
        }
        if let Some(device) = &self.device {
            if device.is_alive() && !device.commands.is_empty() {
                actions.push(Action::Obey);
            }
            if !device.reports.is_empty() {
                actions.push(Action::ReadWorker);
            }
            if device.ready.is_some() {
                actions.push(Action::TakeReady);
            }
        }
        for cpu in 0..self.cpus.len() {
            let follows = match self.cpus[cpu] {
                Cpu::InGuest => !self.target.is_run(),
                Cpu::Parked(epoch) => self.target != RunTarget::Park(epoch) || self.asked[cpu],
                Cpu::Held => self.target == RunTarget::Exit,
                Cpu::SlowExit | Cpu::Exited => false,
            };
            if follows {
                actions.push(Action::Follow { cpu });
            }
            if !self.reports[cpu].is_empty() {
                actions.push(Action::Read { cpu });
            }
        }
        actions
    }

    /// What may happen or not.
    fn optional(&self) -> Vec<Action> {
        let budget = &self.budget;
        let mut actions = Vec::new();
        let mut allow = |left: u32, action| {
            if left > 0 {
                actions.push(action);
            }
        };
        allow(budget.pauses, Action::Pause);
        allow(budget.resumes, Action::Resume);
        allow(budget.power_offs, Action::PowerOff);
        allow(budget.shutdowns, Action::Shutdown);
        allow(budget.saves, Action::Save { fails: false });
        allow(budget.saves, Action::Save { fails: true });
        allow(self.vmm.deadline().is_some().into(), Action::Expire);
        for (cpu, state) in self.cpus.iter().enumerate() {
            if *state == Cpu::InGuest {
                let slow_exit = |access| Action::SlowExit { cpu, access };
                allow(budget.slow_exits, slow_exit(Access::Nothing));
                allow(budget.stops, slow_exit(Access::StopVm));
                allow(budget.stops, Action::Stop { cpu });
                allow(budget.stops, Action::Panic { cpu });
                allow(budget.device_accesses, slow_exit(Access::StartDevice));
                allow(budget.device_accesses, slow_exit(Access::ResetDevice));
            }
        }
        if let Some(device) = &self.device {
            if device.worker == WorkerAt::Serving {
                allow(budget.device_faults, Action::FailDevice);
            }
            if device.is_alive() {
                allow(budget.device_faults, Action::PanicWorker);
            }
        }
        actions
    }

    /// Takes `action` and checks what `vmm-main` does about it. Returns `None` once it has exited.
    fn take(mut self, action: Action) -> Option<Self> {
        use ApiErrorKind::{Busy, InvalidState, ShuttingDown};
        use Done::{Answered, AwaitsPause, StartsSave};
        use VmState::{Paused, Pausing, Running, Saving, Stopping};

        match action {
            Action::Pause => {
                self.budget.pauses -= 1;
                let (request, _answer) = request(PauseVm);
                let decision = self.decide(Input::Request(request));
                match (decision.before, decision.after, decision.reply) {
                    (Running | Pausing, Some(Pausing), Some(AwaitsPause))
                    | (Paused, Some(Paused), Some(Answered(Ok(()))))
                    | (Saving, Some(Saving), Some(Answered(Ok(()))))
                    | (Stopping, Some(Stopping), Some(Answered(Err(ShuttingDown)))) => {
                        decision.world
                    }
                    other => panic!("{other:?}"),
                }
            }
            Action::Resume => {
                self.budget.resumes -= 1;
                let (request, _answer) = request(ResumeVm);
                let decision = self.decide(Input::Request(request));
                match (decision.before, decision.after, decision.reply) {
                    (Running | Pausing | Paused, Some(Running), Some(Answered(Ok(()))))
                    | (Saving, Some(Saving), Some(Answered(Err(Busy))))
                    | (Stopping, Some(Stopping), Some(Answered(Err(ShuttingDown)))) => {
                        decision.world
                    }
                    other => panic!("{other:?}"),
                }
            }
            Action::PowerOff => {
                self.budget.power_offs -= 1;
                let vmm = self.vmm.clone();
                let (request, _answer) = request(PowerOffVm);
                let decision = self.decide(Input::Request(request));
                match (decision.before, decision.after, decision.reply) {
                    (Running | Paused, Some(Stopping), Some(Answered(Ok(())))) => {}
                    // C13: a refused request changes nothing.
                    (Pausing, Some(Pausing), Some(Answered(Err(Busy))))
                    | (Saving, Some(Saving), Some(Answered(Err(Busy))))
                    | (Stopping, Some(Stopping), Some(Answered(Err(ShuttingDown)))) => {
                        let after = decision.world.as_ref().expect("the VMM goes on");
                        assert_eq!(after.vmm, vmm);
                    }
                    other => panic!("{other:?}"),
                }
                decision.world
            }
            Action::Shutdown => {
                self.budget.shutdowns -= 1;
                let (request, _answer) = request(ShutdownVmm);
                let decision = self.decide(Input::Request(request));
                assert_eq!(decision.after, Some(Stopping));
                assert_eq!(decision.reply, Some(Answered(Ok(()))));
                decision.world
            }
            Action::Save { fails } => {
                self.budget.saves -= 1;
                let (request, _answer) = request(save());
                let decision = self.decide(Input::Request(request));
                match (decision.before, decision.after, decision.reply) {
                    (Paused, Some(Saving), Some(StartsSave)) => {
                        let mut world = decision.world.expect("the VMM goes on");
                        world.save = Some(if fails {
                            SaveJob::Writing
                        } else {
                            world.asked.fill(true);
                            SaveJob::Capturing
                        });
                        Some(world)
                    }
                    (Running, Some(Running), Some(Answered(Err(InvalidState))))
                    | (Pausing, Some(Pausing), Some(Answered(Err(Busy))))
                    | (Saving, Some(Saving), Some(Answered(Err(Busy))))
                    | (Stopping, Some(Stopping), Some(Answered(Err(ShuttingDown)))) => {
                        decision.world
                    }
                    other => panic!("{other:?}"),
                }
            }
            Action::FinishSave => {
                self.save = None;
                let (sender, _answer) = oneshot::channel();
                let reply = sender.into();
                let result = Ok(());
                let decision = self.decide(Input::Saved { reply, result });
                match (decision.before, decision.after, decision.reply) {
                    (Saving, Some(Paused), Some(Answered(Ok(())))) => decision.world,
                    other => panic!("{other:?}"),
                }
            }
            Action::Expire => {
                self.now = self.vmm.deadline().expect("there is a deadline");
                let decision = self.decide(Input::Deadline);
                assert_eq!((decision.before, decision.after), (Stopping, None));
                decision.world
            }
            Action::SlowExit { cpu, access } => {
                let budget = &mut self.budget;
                *(match access {
                    Access::Nothing => &mut budget.slow_exits,
                    Access::StopVm => &mut budget.stops,
                    Access::StartDevice | Access::ResetDevice => &mut budget.device_accesses,
                }) -= 1;
                Some(self.report(cpu, Report::SlowExit(access), Cpu::SlowExit))
            }
            Action::Stop { cpu } => {
                self.budget.stops -= 1;
                Some(self.report(cpu, Report::Stop, Cpu::Held))
            }
            Action::Panic { cpu } => {
                self.budget.stops -= 1;
                Some(self.report(cpu, Report::Exited { panicked: true }, Cpu::Exited))
            }
            Action::Follow { cpu } => Some(match self.target {
                RunTarget::Park(epoch) if self.cpus[cpu] == Cpu::Parked(epoch) => {
                    self.asked[cpu] = false;
                    self.report(cpu, Report::Captured, Cpu::Parked(epoch))
                }
                RunTarget::Run(_) => {
                    self.cpus[cpu] = Cpu::InGuest;
                    self
                }
                RunTarget::Park(epoch) => {
                    self.report(cpu, Report::Parked(epoch), Cpu::Parked(epoch))
                }
                RunTarget::Exit => {
                    self.report(cpu, Report::Exited { panicked: false }, Cpu::Exited)
                }
            }),
            Action::Read { cpu } => {
                let executor = vcpu(cpu as u32);
                let report = self.reports[cpu].pop_front();
                let input = match report.expect("there is a report") {
                    Report::SlowExit(access) => {
                        self.cpus[cpu] = Cpu::InGuest;
                        if let Some(device) = &mut self.device {
                            let was_home = device.holder.is_home();
                            device.access(access, self.target);
                            // C10: a pause does not have to wait for the device again.
                            let pausing = self.vmm.vm_state() == Pausing;
                            assert!(!(pausing && was_home) || device.holder.is_home());
                        }
                        MachineInput::SlowExit {
                            stop: (access == Access::StopVm).then_some(RESET),
                            reply: SlowReply::new(oneshot::channel().0, vec![]),
                        }
                    }
                    Report::Parked(epoch) => MachineInput::Parked { executor, epoch },
                    Report::Captured => MachineInput::Captured(VcpuId::new(cpu as u32)),
                    Report::Stop => MachineInput::Stop(RESET),
                    Report::Exited { panicked } => MachineInput::Exited { executor, panicked },
                };
                self.decide(Input::Machine(input)).world
            }
            Action::Obey => {
                self.device_mut().obey();
                Some(self)
            }
            Action::ReadWorker => {
                let target = self.target;
                let device = self.device_mut();
                let report = device.reports.pop_front().expect("there is a report");
                match report {
                    WorkerReport::Failed if device.demand == Demand::Service => {
                        device.demand = Demand::Nothing;
                    }
                    WorkerReport::Failed => {}
                    WorkerReport::Returned => {
                        assert_eq!(device.holder, Holder::Recalled);
                        device.holder = Holder::Core(());
                    }
                    WorkerReport::Exited { .. } => {
                        device.holder = Holder::Lost;
                        if device.demand == Demand::Service {
                            device.demand = Demand::Nothing;
                        }
                    }
                }
                device.settle(target);
                let parked = device.parked(target);
                let executor = worker();
                let input = if let WorkerReport::Exited { panicked } = report {
                    MachineInput::Exited { executor, panicked }
                } else if let Some(epoch) = parked {
                    MachineInput::Parked { executor, epoch }
                } else {
                    return Some(self);
                };
                self.decide(Input::Machine(input)).world
            }
            Action::TakeReady => {
                let epoch = self.device_mut().ready.take().expect("the device is ready");
                let executor = worker();
                self.decide(Input::Machine(MachineInput::Parked { executor, epoch }))
                    .world
            }
            Action::FailDevice => {
                self.budget.device_faults -= 1;
                self.device_mut().reports.push_back(WorkerReport::Failed);
                Some(self)
            }
            Action::PanicWorker => {
                self.budget.device_faults -= 1;
                let device = self.device_mut();
                device.worker = WorkerAt::Panicked;
                let panicked = true;
                device.reports.push_back(WorkerReport::Exited { panicked });
                Some(self)
            }
        }
    }

    fn device_mut(&mut self) -> &mut Device {
        self.device.as_mut().expect("there is a device")
    }

    fn report(mut self, cpu: usize, report: Report, next: Cpu) -> Self {
        self.reports[cpu].push_back(report);
        self.cpus[cpu] = next;
        self
    }

    /// Feeds `input` to the decision layer, executes the effects, and checks what must hold for any
    /// input.
    fn decide(mut self, input: Input) -> Decision {
        let before = self.vmm.vm_state();
        let slow_exit = matches!(input, Input::Machine(MachineInput::SlowExit { .. }));
        let owes_reply = matches!(input, Input::Request(_) | Input::Saved { .. });

        let (outcome, done) = feed(self.vmm, self.now, input);

        let mut replies = Vec::new();
        let mut slow_exits = 0;
        let mut unmapped = None;
        for done in done {
            let target = match done {
                Done::ParkAll(epoch) => RunTarget::Park(epoch),
                Done::FreezeClock => {
                    assert!(!self.clock_frozen, "stopped twice");
                    self.clock_frozen = true;
                    continue;
                }
                Done::RunAll => {
                    self.clock_frozen = false;
                    RunTarget::default()
                }
                Done::ExitAll => RunTarget::Exit,
                Done::WritesSnapshot => {
                    // All of the machine has been read, and nothing can change it.
                    assert_eq!(
                        self.save.replace(SaveJob::Writing),
                        Some(SaveJob::Capturing)
                    );
                    assert!(self.cpus.iter().all(|cpu| matches!(cpu, Cpu::Parked(_))));
                    assert!(self.asked.iter().all(|asked| !asked));
                    assert!(self.reports.iter().all(VecDeque::is_empty));
                    continue;
                }
                Done::AbandonsJob => {
                    assert!(self.save.take().is_some());
                    continue;
                }
                Done::Answered(_) | Done::AwaitsPause | Done::StartsSave => {
                    replies.push(done);
                    continue;
                }
                Done::SlowExitCompleted => {
                    slow_exits += 1;
                    continue;
                }
                Done::TornDown { unmapped: proof } => {
                    assert_eq!(unmapped.replace(proof), None);
                    continue;
                }
                Done::Described(_) | Done::StartsRestore => {
                    unreachable!("nothing asks for it")
                }
            };
            // C2: a vCPU told to exit is told nothing else.
            assert_ne!(self.target, RunTarget::Exit);
            // A vCPU must know its new target before an answer lets it, or a client, go on.
            assert!(replies.is_empty() && slow_exits == 0);
            self.target = target;
            if let Some(device) = &mut self.device {
                device.settle(target);
                device.ready = device.parked(target);
            }
        }
        assert_eq!(slow_exits, usize::from(slow_exit));

        // C9: every request is answered exactly once, or waits for the pause or the save in progress.
        assert_eq!(replies.len(), usize::from(owes_reply));
        let reply = replies.pop();
        let after = match &outcome {
            Outcome::Continue(vmm) => Some(vmm.vm_state()),
            Outcome::Exit(_) => None,
        };
        assert!(reply != Some(Done::AwaitsPause) || after == Some(VmState::Pausing));

        let world = match outcome {
            Outcome::Continue(vmm) => {
                assert_eq!(unmapped, None);
                let mut world = Self { vmm, ..self };
                if reply == Some(Done::StartsSave) {
                    // What becomes of it is up to the caller.
                    world.save = Some(SaveJob::Writing);
                }
                world.check_state(&before);
                Some(world)
            }
            Outcome::Exit(facts) => {
                // C8: guest memory is unmapped exactly if no thread is left.
                let all_exited = self.cpus.iter().all(|cpu| *cpu == Cpu::Exited)
                    && self.reports.iter().all(VecDeque::is_empty)
                    && self.device.as_ref().is_none_or(|device| {
                        // C15 is part of this: no worker exits by itself without a flush.
                        !device.is_alive() && device.reports.is_empty()
                    });
                assert_eq!(unmapped, Some(all_exited));
                assert_ne!(facts, ExitFacts::default());
                None
            }
        };
        Decision {
            world,
            before,
            after,
            reply,
        }
    }

    fn check_state(&self, before: &VmState) {
        let state = self.vmm.vm_state();
        // The clocks of a stopping machine never matter again.
        if state != VmState::Stopping {
            let stands_still = matches!(state, VmState::Paused | VmState::Saving);
            assert_eq!(self.clock_frozen, stands_still);
        }
        // Whoever asked for a snapshot gets an answer, because this is not left without one.
        assert_eq!(self.save.is_some(), state == VmState::Saving);
        match state {
            // C14: the vCPUs of a running VM are all told to run, and no device that works is idle.
            VmState::Running => {
                assert!(self.target.is_run());
                if let Some(device) = &self.device {
                    let idle = matches!(device.holder, Holder::Core(()));
                    assert!(!idle || device.demand == Demand::Nothing);
                }
            }
            VmState::Pausing => assert!(matches!(self.target, RunTarget::Park(_))),
            // C4: all vCPUs are parked in the current round, with nothing in flight, except for what
            // they were asked for since.
            VmState::Paused | VmState::Saving => {
                let RunTarget::Park(epoch) = self.target else {
                    panic!("{:?}", self.target);
                };
                assert!(self.cpus.iter().all(|cpu| *cpu == Cpu::Parked(epoch)));
                let is_quiet = |reports: &VecDeque<_>| {
                    let mut reports = reports.iter();
                    reports.all(|report| {
                        state == VmState::Saving && matches!(report, Report::Captured)
                    })
                };
                assert!(self.reports.iter().all(is_quiet));
                if let Some(device) = &self.device {
                    device.assert_parked();
                }
            }
            VmState::Stopping => assert_eq!(self.target, RunTarget::Exit),
            other => panic!("{other:?}"),
        }
        // C7: stopping is final.
        assert!(*before != VmState::Stopping || state == VmState::Stopping);
    }
}

/// Takes every action in every state that can be reached from `start`, in which the VM has just been
/// told to run for the first time.
fn explore(start: World) {
    let saves = start.budget.saves > 0;
    let mut seen = HashSet::new();
    let mut reached = BTreeSet::new();
    let mut queue: VecDeque<_> = (0..=start.cpus.len())
        .map(|held| (start.clone().with_held(held), Vec::new()))
        .collect();
    while let Some((world, trace)) = queue.pop_front() {
        let _show = ShowOnPanic(&trace);
        let due = world.due();
        // C1: what the threads do on their own, which always comes to an end, gets the VMM out of a
        // transitional state without a client or a timeout, and the device out of a reset.
        let state = world.vmm.vm_state();
        let transitional = matches!(
            state,
            VmState::Pausing | VmState::Saving | VmState::Stopping
        );
        let device = world.device.as_ref();
        let resetting = device.is_some_and(|device| device.demand == Demand::Reset);
        let waits = transitional || resetting;
        assert!(!(waits && due.is_empty()), "stuck in {world:#?}");
        reached.insert(format!("{state:?}"));

        for action in due.into_iter().chain(world.optional()) {
            let trace = Vec::from_iter(trace.iter().copied().chain([action]));
            let _show = ShowOnPanic(&trace);
            if let Some(next) = world.clone().take(action) {
                if seen.insert(format!("{next:?}")) {
                    queue.push_back((next, trace.clone()));
                }
            } else {
                reached.insert("Exited".to_owned());
            }
        }
    }
    eprintln!("explored {} states", seen.len());
    let all = ["Exited", "Paused", "Pausing", "Running", "Stopping"];
    let mut all = BTreeSet::from(all.map(str::to_owned));
    all.extend(saves.then(|| "Saving".to_owned()));
    assert_eq!(reached, all);
}

#[test]
fn every_order_of_inputs_keeps_the_invariants() {
    explore(World::new(
        2,
        Budget {
            pauses: 2,
            resumes: 2,
            power_offs: 1,
            shutdowns: 1,
            saves: 0,
            slow_exits: 1,
            stops: 1,
            device_accesses: 0,
            device_faults: 0,
        },
    ));
}

#[test]
fn every_order_of_inputs_keeps_the_invariants_with_a_device() {
    explore(World::with_device(
        1,
        Budget {
            pauses: 2,
            resumes: 2,
            power_offs: 0,
            shutdowns: 1,
            saves: 0,
            slow_exits: 0,
            stops: 1,
            device_accesses: 3,
            device_faults: 1,
        },
    ));
}

#[test]
fn every_order_of_inputs_keeps_the_invariants_while_saving() {
    explore(World::new(
        2,
        Budget {
            pauses: 2,
            resumes: 1,
            power_offs: 1,
            shutdowns: 1,
            saves: 2,
            slow_exits: 0,
            stops: 1,
            device_accesses: 0,
            device_faults: 0,
        },
    ));
}

#[test]
fn every_order_of_inputs_keeps_the_invariants_while_saving_a_device() {
    explore(World::with_device(
        1,
        Budget {
            pauses: 1,
            resumes: 1,
            power_offs: 0,
            shutdowns: 1,
            saves: 2,
            slow_exits: 0,
            stops: 1,
            device_accesses: 2,
            device_faults: 1,
        },
    ));
}
