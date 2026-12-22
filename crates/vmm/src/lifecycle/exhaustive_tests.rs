//! Explores every order in which a small machine's inputs can reach the decision layer.
//!
//! The decision layer is the real one. The vCPU threads around it are a model of `vcpu::thread`
//! that takes the same steps as `docs/specs/lifecycle/QuiesceAndStop.tla`, so this checks the code
//! against the invariants that TLC checks on the protocol. C1 to C14 are their numbers in
//! `docs/drafts/lifecycle-concurrency.md`.
//!
//! A [`Budget`] limits what clients, the guest and faults do, which keeps the number of states
//! finite. Within it, everything happens in every possible order.
//!
//! When a `PauseVm` that waits is answered (the rest of C9, and C11) is up to
//! [`crate::pause_waiters`], which has tests of its own. What it needs from here is that nobody
//! starts to wait unless the VMM is pausing, and that pausing always ends.

use std::collections::{BTreeSet, HashSet, VecDeque};
use std::time::Instant;
use std::{array, thread};

use api::ApiErrorKind;
use api::instance_info::VmState;
use api::lifecycle::{PauseVm, PowerOffVm, ResumeVm, ShutdownVmm};

use crate::lifecycle::facts::ExitFacts;
use crate::lifecycle::testing::{self, RESET, vcpu};
use crate::lifecycle::tests::{Done, Outcome, feed, request};
use crate::lifecycle::vmm::{Input, MachineInput, Vmm};
use crate::vcpu::{ParkEpoch, RunTarget, SlowReply};

const VCPUS: usize = 2;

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
    SlowExit { stops: bool },
    Parked(ParkEpoch),
    Stop,
    Exited { panicked: bool },
}

/// How often each thing that need not happen at all may still happen.
#[derive(Debug, Clone, Copy)]
struct Budget {
    pauses: u32,
    resumes: u32,
    power_offs: u32,
    shutdowns: u32,
    slow_exits: u32,
    /// Slow exits that stop the VM, other guest stops, and panics.
    stops: u32,
}

#[derive(Debug, Clone, Copy)]
enum Action {
    Pause,
    Resume,
    PowerOff,
    Shutdown,
    /// Stopping has taken too long.
    Expire,
    SlowExit {
        cpu: usize,
        stops: bool,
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
}

/// Everything the future depends on.
#[derive(Debug, Clone)]
struct World {
    vmm: Vmm,
    now: Instant,
    target: RunTarget,
    cpus: [Cpu; VCPUS],
    reports: [VecDeque<Report>; VCPUS],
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
    fn new(budget: Budget) -> Self {
        Self {
            vmm: testing::running(VCPUS as u32),
            now: Instant::now(),
            target: RunTarget::Run,
            cpus: [Cpu::InGuest; VCPUS],
            reports: array::from_fn(|_| VecDeque::new()),
            budget,
        }
    }

    /// What has to happen sooner or later for as long as it can.
    fn due(&self) -> Vec<Action> {
        let mut actions = Vec::new();
        for cpu in 0..VCPUS {
            let follows = match self.cpus[cpu] {
                Cpu::InGuest => self.target != RunTarget::Run,
                Cpu::Parked(epoch) => self.target != RunTarget::Park(epoch),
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
        allow(self.vmm.deadline().is_some().into(), Action::Expire);
        for (cpu, state) in self.cpus.iter().enumerate() {
            if *state == Cpu::InGuest {
                allow(budget.slow_exits, Action::SlowExit { cpu, stops: false });
                allow(budget.stops, Action::SlowExit { cpu, stops: true });
                allow(budget.stops, Action::Stop { cpu });
                allow(budget.stops, Action::Panic { cpu });
            }
        }
        actions
    }

    /// Takes `action` and checks what `vmm-main` does about it. Returns `None` once it has exited.
    fn take(mut self, action: Action) -> Option<Self> {
        use ApiErrorKind::{Busy, ShuttingDown};
        use Done::{Answered, AwaitsPause};
        use VmState::{Paused, Pausing, Running, Stopping};

        match action {
            Action::Pause => {
                self.budget.pauses -= 1;
                let (request, _answer) = request(PauseVm);
                let decision = self.decide(Input::Request(request));
                match (decision.before, decision.after, decision.reply) {
                    (Running | Pausing, Some(Pausing), Some(AwaitsPause))
                    | (Paused, Some(Paused), Some(Answered(Ok(()))))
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
            Action::Expire => {
                self.now = self.vmm.deadline().expect("there is a deadline");
                let decision = self.decide(Input::Deadline);
                assert_eq!((decision.before, decision.after), (Stopping, None));
                decision.world
            }
            Action::SlowExit { cpu, stops } => {
                let budget = &mut self.budget;
                *(if stops {
                    &mut budget.stops
                } else {
                    &mut budget.slow_exits
                }) -= 1;
                Some(self.report(cpu, Report::SlowExit { stops }, Cpu::SlowExit))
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
                RunTarget::Run => {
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
                    Report::SlowExit { stops } => {
                        self.cpus[cpu] = Cpu::InGuest;
                        MachineInput::SlowExit {
                            stop: stops.then_some(RESET),
                            reply: SlowReply::new(oneshot::channel().0, vec![]),
                        }
                    }
                    Report::Parked(epoch) => MachineInput::Parked { executor, epoch },
                    Report::Stop => MachineInput::Stop(RESET),
                    Report::Exited { panicked } => MachineInput::Exited { executor, panicked },
                };
                self.decide(Input::Machine(input)).world
            }
        }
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
        let is_request = matches!(input, Input::Request(_));

        let (outcome, done) = feed(self.vmm, self.now, input);

        let mut replies = Vec::new();
        let mut slow_exits = 0;
        let mut unmapped = None;
        for done in done {
            let target = match done {
                Done::ParkAll(epoch) => RunTarget::Park(epoch),
                Done::RunAll => RunTarget::Run,
                Done::ExitAll => RunTarget::Exit,
                Done::Answered(_) | Done::AwaitsPause => {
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
                Done::Described(_) => unreachable!("nothing asks for it"),
            };
            // C2: a vCPU told to exit is told nothing else.
            assert_ne!(self.target, RunTarget::Exit);
            // A vCPU must know its new target before an answer lets it, or a client, go on.
            assert!(replies.is_empty() && slow_exits == 0);
            self.target = target;
        }
        assert_eq!(slow_exits, usize::from(slow_exit));

        // C9: every request is answered exactly once, or waits for the pause in progress.
        assert_eq!(replies.len(), usize::from(is_request));
        let reply = replies.pop();
        let after = match &outcome {
            Outcome::Continue(vmm) => Some(vmm.vm_state()),
            Outcome::Exit(_) => None,
        };
        assert!(reply != Some(Done::AwaitsPause) || after == Some(VmState::Pausing));

        let world = match outcome {
            Outcome::Continue(vmm) => {
                assert_eq!(unmapped, None);
                let world = Self { vmm, ..self };
                world.check_state(&before);
                Some(world)
            }
            Outcome::Exit(facts) => {
                // C8: guest memory is unmapped exactly if no vCPU thread is left.
                let all_exited = self.cpus == [Cpu::Exited; VCPUS]
                    && self.reports.iter().all(VecDeque::is_empty);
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
        match state {
            // C14: the vCPUs of a running VM are all told to run.
            VmState::Running => assert_eq!(self.target, RunTarget::Run),
            VmState::Pausing => assert!(matches!(self.target, RunTarget::Park(_))),
            // C4: all vCPUs are parked in the current round, with nothing in flight.
            VmState::Paused => {
                let RunTarget::Park(epoch) = self.target else {
                    panic!("{:?}", self.target);
                };
                assert_eq!(self.cpus, [Cpu::Parked(epoch); VCPUS]);
                assert!(self.reports.iter().all(VecDeque::is_empty));
            }
            VmState::Stopping => assert_eq!(self.target, RunTarget::Exit),
            other => panic!("{other:?}"),
        }
        // C7: stopping is final.
        assert!(*before != VmState::Stopping || state == VmState::Stopping);
    }
}

#[test]
fn every_order_of_inputs_keeps_the_invariants() {
    let budget = Budget {
        pauses: 2,
        resumes: 2,
        power_offs: 1,
        shutdowns: 1,
        slow_exits: 1,
        stops: 1,
    };
    let mut seen = HashSet::new();
    let mut reached = BTreeSet::new();
    let mut queue = VecDeque::from([(World::new(budget), Vec::new())]);
    while let Some((world, trace)) = queue.pop_front() {
        let _show = ShowOnPanic(&trace);
        let due = world.due();
        // C1: what vCPUs and `vmm-main` do on their own, which always comes to an end, gets the VMM
        // out of a transitional state without a client or a timeout.
        let state = world.vmm.vm_state();
        let transitional = matches!(state, VmState::Pausing | VmState::Stopping);
        assert!(!(transitional && due.is_empty()), "stuck in {world:#?}");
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
    assert_eq!(reached, all.map(str::to_owned).into());
}
