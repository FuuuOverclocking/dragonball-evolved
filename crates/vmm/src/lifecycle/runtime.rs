use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc as blocking};
use std::time::{Duration, Instant};

use anyhow::Result;
use api::lifecycle::LifecyclePolicy;
use api::{ApiError, ApiResult};
use tokio::sync::mpsc;

use super::*;
use crate::snapshot::{Preparation, SnapshotLeaseEnded};

pub(crate) enum RunningGuest {
    Resident(Machine<state::Running>),
}
pub(crate) enum Guest {
    Running(RunningGuest),
    Paused(Machine<state::Paused>),
    Busy(Busy),
}
pub(crate) enum Busy {
    WaitingDomains {
        resources: Resources,
        epoch: OperationEpoch,
        waiters: Vec<RequestId>,
    },
    Transition {
        kind: BusyKind,
        task: TaskScene,
        waiters: Vec<RequestId>,
    },
    SnapshotWriter {
        machine: Machine<state::Leased>,
        task: TaskScene,
        fence: blocking::Receiver<()>,
        goal: Arc<AtomicBool>,
        waiters: Vec<RequestId>,
    },
}
pub(crate) enum ImportGoal {
    Build,
    Start,
    Restore,
}
pub(crate) struct Importing {
    draft: ConfigDraft,
    task: TaskScene,
    goal: ImportGoal,
    waiters: Vec<RequestId>,
}
pub(crate) enum Scene {
    Empty,
    Resident(Resources),
    Pending(TaskScene),
    Reclaimed,
    Detached(TaskScene),
}
#[derive(Debug)]
pub(crate) enum DiagnosticFreeze {
    Unconfirmed,
    ResourcesReclaimed,
    ReclamationFailed,
}
pub(crate) struct HeldScene {
    scene: Scene,
    facts: ExitFacts,
    freeze: DiagnosticFreeze,
}
pub(crate) struct Stopping {
    scene: Scene,
    convergence: Convergence,
    allow_hold: bool,
}
pub(crate) enum Vmm {
    Configuring(ConfigDraft),
    Importing(Importing),
    Owned { guest: Guest },
    Stopping(Stopping),
    ErrorHeld(HeldScene),
}
impl Vmm {
    pub(crate) fn diagnostic(&self) -> Option<api::instance_info::DiagnosticScene> {
        match self {
            Self::ErrorHeld(held) => Some(api::instance_info::DiagnosticScene {
                freeze_confirmed: false,
                residual_task: matches!(held.scene, Scene::Pending(_) | Scene::Detached(_)),
                resources_reclaimed: matches!(held.freeze, DiagnosticFreeze::ResourcesReclaimed),
            }),
            _ => None,
        }
    }
    pub(crate) fn phase(&self) -> Phase {
        match self {
            Self::Configuring(_) => Phase::Configuring,
            Self::Importing(_) => Phase::Importing,
            Self::Owned { guest } => Phase::Owned(match guest {
                Guest::Running(_) => GuestPhase::Running,
                Guest::Paused(_) => GuestPhase::Paused,
                Guest::Busy(Busy::WaitingDomains { .. }) => GuestPhase::Busy(BusyKind::Pausing),
                Guest::Busy(Busy::Transition { kind, .. }) => GuestPhase::Busy(*kind),
                Guest::Busy(Busy::SnapshotWriter { .. }) => {
                    GuestPhase::Busy(BusyKind::Snapshotting)
                }
            }),
            Self::Stopping(_) => Phase::Stopping,
            Self::ErrorHeld(_) => Phase::ErrorHeld,
        }
    }
}

pub(crate) struct TaskScene {
    epoch: OperationEpoch,
    machine: Option<MachineId>,
    stops: Option<StopHandles>,
}
impl TaskScene {
    fn freeze(&self) {
        if let Some(stops) = &self.stops {
            stops.request_freeze();
        }
    }
    fn stop(&self) {
        if let Some(stops) = &self.stops {
            stops.request_stop();
        }
    }
}

enum Completion {
    Imported(Result<Machine<state::Paused>>),
    Paused(Result<(Machine<state::Paused>, Result<()>), (Resources, anyhow::Error)>),
    Resumed(Result<Machine<state::Running>, (Machine<state::Paused>, anyhow::Error)>),
    Signalled(Result<()>),
    SnapshotPrepared(Preparation),
    SnapshotWritten(Result<()>, SnapshotLeaseEnded),
    Reclaimed(ExitFacts, Option<AllExited>),
    SceneReturned(Resources),
    TaskPanicked,
    RecoveredPanic(Resources),
}
pub(crate) struct RetainedScene {
    pub(super) epoch: OperationEpoch,
    pub(super) resources: Resources,
}
pub(crate) struct TaskEvent {
    epoch: OperationEpoch,
    completion: Completion,
}
pub(crate) enum RuntimeEvent {
    Task(TaskEvent),
    Retained(RetainedScene),
    Report(VcpuId, VcpuReport),
    ReportsClosed,
    Deadline,
}
pub(crate) enum LoopControl {
    Continue,
    Exit(ExitFacts),
}

struct PendingSignal {
    machine: MachineId,
    reply: Option<RequestId>,
    // Only the off-loop reclaimer may wait on this fence; it owns no VM resources.
    fence: Option<blocking::Receiver<()>>,
}

pub(crate) struct Runtime {
    pub(crate) vmm: Vmm,
    ctx: Arc<ProcessContext>,
    policy: LifecyclePolicy,
    epoch: u64,
    next_machine: u64,
    tx: mpsc::UnboundedSender<TaskEvent>,
    rx: mpsc::UnboundedReceiver<TaskEvent>,
    retention_tx: mpsc::UnboundedSender<RetainedScene>,
    retention_rx: mpsc::UnboundedReceiver<RetainedScene>,
    reports: Option<mpsc::UnboundedReceiver<(VcpuId, VcpuReport)>>,
    deadline: Option<(OperationEpoch, Instant)>,
    pending_signals: BTreeMap<u64, PendingSignal>,
    replies: Replies,
}
fn api_error(error: impl std::fmt::Display) -> ApiResult<()> {
    Err(ApiError::msg(error.to_string()))
}
fn interrupted(waiters: Vec<RequestId>, replies: &mut Replies) {
    for waiter in waiters {
        replies.push((
            waiter,
            api_error("operation interrupted by shutdown or fatal fault"),
        ));
    }
}
impl Runtime {
    pub(crate) fn new(ctx: Arc<ProcessContext>) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let (retention_tx, retention_rx) = mpsc::unbounded_channel();
        Self {
            vmm: Vmm::Configuring(Default::default()),
            ctx,
            policy: Default::default(),
            epoch: 0,
            next_machine: 0,
            tx,
            rx,
            retention_tx,
            retention_rx,
            reports: None,
            deadline: None,
            pending_signals: BTreeMap::new(),
            replies: Vec::new(),
        }
    }
    fn epoch(&mut self) -> OperationEpoch {
        self.epoch = self
            .epoch
            .checked_add(1)
            .expect("operation epoch exhausted");
        OperationEpoch(self.epoch)
    }
    fn spawn(&self, epoch: OperationEpoch, work: impl FnOnce() -> Completion + Send + 'static) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let completion = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
                .unwrap_or(Completion::TaskPanicked);
            // A closed loop never drops a returned owner on the control thread.
            if let Err(event) = tx.send(TaskEvent { epoch, completion }) {
                dispose(event.0.completion, epoch);
            }
        });
    }
    fn ticket<S>(&mut self, machine: &Machine<S>) -> TaskScene {
        let epoch = self.epoch();
        machine.resources.set_task_epoch(epoch);
        TaskScene {
            epoch,
            machine: Some(machine.resources.id),
            stops: Some(machine.stop_handle()),
        }
    }
    fn pause_deadline(&mut self, epoch: OperationEpoch) {
        self.deadline = Some((
            epoch,
            Instant::now()
                .checked_add(Duration::from_millis(self.policy.pause_timeout_ms.get()))
                .expect("validated lifecycle deadline"),
        ));
    }
    fn stop_deadline(&mut self, epoch: OperationEpoch) {
        self.deadline = self.policy.stopping_timeout_ms.map(|ms| {
            (
                epoch,
                Instant::now()
                    .checked_add(Duration::from_millis(ms.get()))
                    .expect("validated lifecycle deadline"),
            )
        });
    }
    pub(crate) fn take_replies(&mut self) -> Replies {
        std::mem::take(&mut self.replies)
    }
    pub(crate) async fn next_event(&mut self) -> RuntimeEvent {
        let deadline = self.deadline.map(|(_, deadline)| deadline);
        tokio::select! {
            biased;
            () = async {
                match deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
                    None => std::future::pending().await,
                }
            } => RuntimeEvent::Deadline,
            report = async {
                match &mut self.reports {
                    Some(reports) => reports.recv().await,
                    None => std::future::pending().await,
                }
            } => match report {
                Some((id, report)) => RuntimeEvent::Report(id, report),
                None => { self.reports = None; RuntimeEvent::ReportsClosed },
            },
            scene = self.retention_rx.recv() => RuntimeEvent::Retained(scene.expect("runtime retention sender retained")),
            event = self.rx.recv() => RuntimeEvent::Task(event.expect("runtime task sender retained")),
        }
    }
    fn attach<S>(&mut self, machine: &mut Machine<S>) {
        if self.policy.error_hold {
            machine.resources.retain_panics(self.retention_tx.clone());
        }
        if let Some(reports) = machine.resources.vcpus.reports.take() {
            self.reports = Some(reports);
        }
    }
    pub(crate) fn input(&mut self, input: Input) -> LoopControl {
        match input {
            Input::Op(id, op) => self.operation(id, op),
            Input::Vcpu(id, report) => self.report(id, report),
        }
    }
    pub(crate) fn operation(&mut self, id: RequestId, op: Op) -> LoopControl {
        let action = match rules::admit(self.vmm.phase(), op) {
            Ok(action) => action,
            Err(error) => {
                self.replies
                    .push((id, api_error(format!("operation rejected: {error:?}"))));
                return LoopControl::Continue;
            }
        };
        let current = std::mem::replace(&mut self.vmm, Vmm::Configuring(Default::default()));
        match (current, action) {
            (Vmm::Configuring(draft), rules::Action::Edit(edit)) => {
                self.vmm = Vmm::Configuring(draft.edit(edit));
                self.replies.push((id, Ok(())));
            }
            (Vmm::Configuring(draft), rules::Action::SetLifecyclePolicy(policy)) => {
                let now = Instant::now();
                let valid = now
                    .checked_add(Duration::from_millis(policy.pause_timeout_ms.get()))
                    .is_some()
                    && policy.stopping_timeout_ms.is_none_or(|ms| {
                        now.checked_add(Duration::from_millis(ms.get())).is_some()
                    });
                self.replies.push((
                    id,
                    if valid {
                        self.policy = policy;
                        Ok(())
                    } else {
                        api_error("lifecycle deadline overflows host clock")
                    },
                ));
                self.vmm = Vmm::Configuring(draft);
            }
            (
                Vmm::Configuring(draft),
                action @ (rules::Action::Build | rules::Action::Start | rules::Action::Restore(_)),
            ) => {
                let epoch = self.epoch();
                self.next_machine = self
                    .next_machine
                    .checked_add(1)
                    .expect("machine identity exhausted");
                let machine = MachineId(self.next_machine);
                let ctx = self.ctx.clone();
                let goal = match action {
                    rules::Action::Restore(config) => {
                        self.spawn(epoch, move || {
                            Completion::Imported(crate::snapshot::restore(
                                &config, &ctx, machine, epoch,
                            ))
                        });
                        ImportGoal::Restore
                    }
                    rules::Action::Build | rules::Action::Start => {
                        let spec = match draft.validate() {
                            Ok(spec) => spec,
                            Err(errors) => {
                                self.vmm = Vmm::Configuring(draft);
                                self.replies.push((
                                    id,
                                    api_error(format!("invalid VM configuration: {errors:?}")),
                                ));
                                return LoopControl::Continue;
                            }
                        };
                        self.spawn(epoch, move || {
                            Completion::Imported(build(&spec, &ctx, machine, epoch))
                        });
                        if action == rules::Action::Start {
                            ImportGoal::Start
                        } else {
                            ImportGoal::Build
                        }
                    }
                    _ => unreachable!(),
                };
                self.vmm = Vmm::Importing(Importing {
                    draft,
                    task: TaskScene {
                        epoch,
                        machine: Some(machine),
                        stops: None,
                    },
                    goal,
                    waiters: vec![id],
                });
            }
            (
                Vmm::Owned {
                    guest: Guest::Running(RunningGuest::Resident(machine)),
                },
                rules::Action::Pause,
            ) => {
                let task = self.ticket(&machine);
                if let Some(stops) = &task.stops {
                    for handle in stops.vcpus.values() {
                        handle.park();
                    }
                }
                self.pause_deadline(task.epoch);
                let resources = machine.into_resources();
                if self.has_signals(resources.id) {
                    self.vmm = Vmm::Owned {
                        guest: Guest::Busy(Busy::WaitingDomains {
                            resources,
                            epoch: task.epoch,
                            waiters: vec![id],
                        }),
                    };
                } else {
                    self.begin_quiesce(resources, task.epoch, vec![id]);
                }
            }
            (
                Vmm::Owned {
                    guest:
                        Guest::Busy(Busy::WaitingDomains {
                            resources,
                            epoch,
                            mut waiters,
                        }),
                },
                rules::Action::JoinPause,
            ) => {
                waiters.push(id);
                self.vmm = Vmm::Owned {
                    guest: Guest::Busy(Busy::WaitingDomains {
                        resources,
                        epoch,
                        waiters,
                    }),
                };
            }
            (
                Vmm::Owned {
                    guest:
                        Guest::Busy(Busy::Transition {
                            kind,
                            task,
                            mut waiters,
                        }),
                },
                rules::Action::JoinPause,
            ) => {
                waiters.push(id);
                self.vmm = Vmm::Owned {
                    guest: Guest::Busy(Busy::Transition {
                        kind,
                        task,
                        waiters,
                    }),
                };
            }
            (
                Vmm::Owned {
                    guest: Guest::Paused(machine),
                },
                rules::Action::Resume,
            ) => self.begin_resume(machine, vec![id]),
            (
                Vmm::Owned {
                    guest: Guest::Paused(machine),
                },
                rules::Action::Save(config),
            ) => {
                let task = self.ticket(&machine);
                self.pause_deadline(task.epoch);
                let ctx = self.ctx.clone();
                self.spawn(task.epoch, move || {
                    Completion::SnapshotPrepared(crate::snapshot::prepare(
                        machine, &config, &ctx, task.epoch,
                    ))
                });
                self.vmm = Vmm::Owned {
                    guest: Guest::Busy(Busy::Transition {
                        kind: BusyKind::Snapshotting,
                        task,
                        waiters: vec![id],
                    }),
                };
            }
            (
                Vmm::Owned {
                    guest: Guest::Running(RunningGuest::Resident(machine)),
                },
                rules::Action::PressPowerButton,
            ) => {
                let epoch = self.epoch();
                let bus = machine.resources.devices.io_bus();
                let (done, fence) = blocking::channel();
                self.pending_signals.insert(
                    epoch.0,
                    PendingSignal {
                        machine: machine.resources.id,
                        reply: Some(id),
                        fence: Some(fence),
                    },
                );
                let tx = self.tx.clone();
                std::thread::spawn(move || {
                    // Drop the narrow bus capability, including on panic, before
                    // allowing a stopping owner to release memory and VM fds.
                    let result =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                            bus.press_power_button()
                        }))
                        .unwrap_or_else(|_| {
                            Err(anyhow::anyhow!("power-button injection task panicked"))
                        });
                    // Enqueue the domain completion before releasing the fence,
                    // so reclamation cannot overtake its pending-request tracking.
                    let _ = tx.send(TaskEvent {
                        epoch,
                        completion: Completion::Signalled(result),
                    });
                    let _ = done.send(());
                });
                self.vmm = Vmm::Owned {
                    guest: Guest::Running(RunningGuest::Resident(machine)),
                };
            }
            (current, rules::Action::BeginStopping(trigger) | rules::Action::Exit(trigger)) => {
                self.replies.push((id, Ok(())));
                // Only releasing an existing diagnostic hold forbids holding again.
                let allow_hold = !matches!(&current, Vmm::ErrorHeld(_));
                return self.begin_stopping(current, trigger.into(), allow_hold);
            }
            (Vmm::Stopping(mut stopping), rules::Action::RecordStopTrigger(trigger)) => {
                stopping.convergence = stopping.convergence.merge_facts(trigger.into());
                self.vmm = Vmm::Stopping(stopping);
                self.replies.push((id, Ok(())));
            }
            (current, rules::Action::Done) => {
                self.vmm = current;
                self.replies.push((id, Ok(())));
            }
            (current, _) => {
                self.replies
                    .push((id, api_error("inconsistent admitted operation")));
                return self.fatal(
                    current,
                    FaultFact::InconsistentState {
                        message: "admitted action has no resource transition".into(),
                    }
                    .into(),
                );
            }
        }
        LoopControl::Continue
    }
    fn has_signals(&self, machine: MachineId) -> bool {
        self.pending_signals
            .values()
            .any(|signal| signal.machine == machine)
    }
    fn signal_completed(&mut self, epoch: OperationEpoch, result: Result<()>) -> LoopControl {
        let Some(signal) = self.pending_signals.remove(&epoch.0) else {
            return LoopControl::Continue;
        };
        if let Some(id) = signal.reply {
            self.replies.push((
                id,
                result.map_err(|error| ApiError::msg(format!("{error:#}"))),
            ));
        }
        let ready = matches!(&self.vmm,
            Vmm::Owned { guest: Guest::Busy(Busy::WaitingDomains { resources, .. }) }
                if resources.id == signal.machine && !self.has_signals(signal.machine));
        if ready {
            let current = std::mem::replace(&mut self.vmm, Vmm::Configuring(Default::default()));
            if let Vmm::Owned {
                guest:
                    Guest::Busy(Busy::WaitingDomains {
                        resources,
                        epoch,
                        waiters,
                    }),
            } = current
            {
                self.begin_quiesce(resources, epoch, waiters);
            } else {
                self.vmm = current;
            }
        }
        LoopControl::Continue
    }
    fn begin_quiesce(
        &mut self,
        resources: Resources,
        epoch: OperationEpoch,
        waiters: Vec<RequestId>,
    ) {
        // All accepted PM jobs have ended. Only quiesce can produce AllQuiesced;
        // retaining the admission epoch also retains the original pause budget.
        resources.set_task_epoch(epoch);
        let task = TaskScene {
            epoch,
            machine: Some(resources.id),
            stops: Some(resources.stop_handle()),
        };
        self.spawn(epoch, move || Completion::Paused(resources.quiesce(epoch)));
        self.vmm = Vmm::Owned {
            guest: Guest::Busy(Busy::Transition {
                kind: BusyKind::Pausing,
                task,
                waiters,
            }),
        };
    }
    fn begin_resume(&mut self, machine: Machine<state::Paused>, waiters: Vec<RequestId>) {
        let task = self.ticket(&machine);
        self.pause_deadline(task.epoch);
        self.spawn(task.epoch, move || Completion::Resumed(machine.resume()));
        self.vmm = Vmm::Owned {
            guest: Guest::Busy(Busy::Transition {
                kind: BusyKind::Freezing,
                task,
                waiters,
            }),
        };
    }
    fn scene(&mut self, current: Vmm, stopping: bool) -> Scene {
        for signal in self.pending_signals.values_mut() {
            if let Some(id) = signal.reply.take() {
                interrupted(vec![id], &mut self.replies);
            }
        }
        match current {
            Vmm::Configuring(_) => Scene::Empty,
            Vmm::Importing(import) => {
                interrupted(import.waiters, &mut self.replies);
                Scene::Pending(import.task)
            }
            Vmm::Owned { guest } => match guest {
                Guest::Running(RunningGuest::Resident(machine)) => {
                    Scene::Resident(machine.into_resources())
                }
                Guest::Paused(machine) => Scene::Resident(machine.into_resources()),
                Guest::Busy(Busy::WaitingDomains {
                    resources, waiters, ..
                }) => {
                    interrupted(waiters, &mut self.replies);
                    Scene::Resident(resources)
                }
                Guest::Busy(Busy::Transition { task, waiters, .. }) => {
                    interrupted(waiters, &mut self.replies);
                    Scene::Pending(task)
                }
                Guest::Busy(Busy::SnapshotWriter {
                    machine,
                    task: _,
                    fence,
                    goal,
                    waiters,
                }) => {
                    interrupted(waiters, &mut self.replies);
                    goal.store(false, Ordering::Release);
                    let task = self.ticket(&machine);
                    let resources = machine.into_resources();
                    if stopping {
                        resources.stop_handle().request_stop();
                    } else {
                        resources.stop_handle().request_freeze();
                    }
                    let epoch = task.epoch;
                    self.spawn(epoch, move || {
                        let _ = fence.recv();
                        if stopping {
                            let (facts, proof) = resources.reclaim(epoch);
                            Completion::Reclaimed(facts, proof)
                        } else {
                            Completion::SceneReturned(resources)
                        }
                    });
                    Scene::Pending(task)
                }
            },
            Vmm::ErrorHeld(held) => {
                logger::info!("release diagnostic scene: {:?}", held.freeze);
                held.scene
            }
            Vmm::Stopping(stop) => stop.scene,
        }
    }
    fn start_reclaimer(&mut self, resources: Resources) -> TaskScene {
        let task = TaskScene {
            epoch: self.epoch(),
            machine: Some(resources.id),
            stops: Some(resources.stop_handle()),
        };
        task.stop();
        let fences: Vec<_> = self
            .pending_signals
            .values_mut()
            .filter(|signal| signal.machine == resources.id)
            .filter_map(|signal| signal.fence.take())
            .collect();
        self.spawn(task.epoch, move || {
            // Stop admission was closed before waiting. Queued PM jobs reject,
            // and an uncancellable in-flight ioctl keeps the sole owner here.
            for fence in fences {
                let _ = fence.recv();
            }
            let (facts, proof) = resources.reclaim(task.epoch);
            Completion::Reclaimed(facts, proof)
        });
        task
    }
    fn begin_stopping(
        &mut self,
        current: Vmm,
        mut facts: ExitFacts,
        allow_hold: bool,
    ) -> LoopControl {
        if let Vmm::ErrorHeld(held) = &current {
            facts = facts.merge(held.facts.clone());
        }
        let scene = self.scene(current, true);
        let scene = match scene {
            Scene::Resident(resources) => Scene::Pending(self.start_reclaimer(resources)),
            Scene::Pending(task) => {
                task.stop();
                Scene::Pending(task)
            }
            scene => scene,
        };
        let epoch = match &scene {
            Scene::Pending(task) => task.epoch,
            _ => self.epoch(),
        };
        self.stop_deadline(epoch);
        if matches!(scene, Scene::Empty | Scene::Reclaimed | Scene::Detached(_)) {
            self.deadline = None;
            return LoopControl::Exit(facts);
        }
        let mut members = BTreeSet::from([ResourceId::Task(epoch.0)]);
        if let Scene::Pending(task) = &scene
            && let Some(stops) = &task.stops
        {
            members.extend(stops.members.iter().cloned());
        }
        self.vmm = Vmm::Stopping(Stopping {
            scene,
            convergence: Convergence::new(members, facts),
            allow_hold,
        });
        LoopControl::Continue
    }
    fn fatal(&mut self, current: Vmm, facts: ExitFacts) -> LoopControl {
        if should_error_hold(&facts, &self.policy) {
            let scene = self.scene(current, false);
            match &scene {
                Scene::Resident(resources) => resources.stop_handle().request_freeze(),
                Scene::Pending(task) => task.freeze(),
                _ => {}
            }
            self.deadline = None;
            logger::error!("ErrorHeld, freeze unconfirmed: {facts:?}");
            self.vmm = Vmm::ErrorHeld(HeldScene {
                scene,
                facts,
                freeze: DiagnosticFreeze::Unconfirmed,
            });
            LoopControl::Continue
        } else {
            self.begin_stopping(current, facts, true)
        }
    }
    pub(crate) fn reports_closed(&mut self) -> LoopControl {
        if matches!(self.vmm, Vmm::Owned { .. }) {
            let current = std::mem::replace(&mut self.vmm, Vmm::Configuring(Default::default()));
            self.fatal(
                current,
                FaultFact::InconsistentState {
                    message: "vCPU report channel closed outside teardown".into(),
                }
                .into(),
            )
        } else {
            LoopControl::Continue
        }
    }
    pub(crate) fn report(&mut self, id: VcpuId, report: VcpuReport) -> LoopControl {
        let expected = match &self.vmm {
            Vmm::Owned {
                guest: Guest::Running(RunningGuest::Resident(machine)),
            } => machine.resources.vcpus.handles.contains_key(&id),
            Vmm::Owned {
                guest: Guest::Paused(machine),
            } => machine.resources.vcpus.handles.contains_key(&id),
            Vmm::Owned {
                guest: Guest::Busy(Busy::SnapshotWriter { machine, .. }),
            } => machine.resources.vcpus.handles.contains_key(&id),
            Vmm::Owned {
                guest: Guest::Busy(Busy::WaitingDomains { resources, .. }),
            } => resources.vcpus.handles.contains_key(&id),
            Vmm::Owned {
                guest: Guest::Busy(Busy::Transition { task, .. }),
            } => task
                .stops
                .as_ref()
                .is_some_and(|stops| stops.vcpus.contains_key(&id)),
            Vmm::Stopping(_) | Vmm::ErrorHeld(_) => true,
            _ => false,
        };
        if !expected || report == VcpuReport::Parked {
            return LoopControl::Continue;
        }
        let facts = ExitFacts::from_vcpu_report(id, report);
        match &mut self.vmm {
            Vmm::Stopping(stop) => {
                stop.convergence = stop
                    .convergence
                    .clone()
                    .record(ResourceId::Vcpu(id), ResourceReport::Observed(facts));
                LoopControl::Continue
            }
            Vmm::ErrorHeld(held) => {
                held.facts = held.facts.clone().merge(facts);
                LoopControl::Continue
            }
            _ => {
                let current =
                    std::mem::replace(&mut self.vmm, Vmm::Configuring(Default::default()));
                let facts = stray_report(id, report);
                if should_error_hold(&facts, &self.policy) {
                    self.fatal(current, facts)
                } else {
                    self.begin_stopping(current, facts, true)
                }
            }
        }
    }
    pub(crate) fn timeout(&mut self) -> LoopControl {
        self.deadline = None;
        let current = std::mem::replace(&mut self.vmm, Vmm::Configuring(Default::default()));
        match current {
            Vmm::Stopping(mut stopping) => {
                stopping.convergence = stopping
                    .convergence
                    .merge_facts(FaultFact::StoppingTimeout.into());
                let facts = stopping.convergence.into_facts();
                if stopping.allow_hold && should_error_hold(&facts, &self.policy) {
                    logger::error!(
                        "ErrorHeld residual task, not a complete frozen scene: {facts:?}"
                    );
                    self.vmm = Vmm::ErrorHeld(HeldScene {
                        scene: stopping.scene,
                        facts,
                        freeze: DiagnosticFreeze::Unconfirmed,
                    });
                    LoopControl::Continue
                } else {
                    LoopControl::Exit(facts)
                }
            }
            current => self.fatal(current, FaultFact::PauseTimeout.into()),
        }
    }
    pub(crate) fn retained(&mut self, scene: RetainedScene) -> LoopControl {
        self.completed(TaskEvent {
            epoch: scene.epoch,
            completion: Completion::RecoveredPanic(scene.resources),
        })
    }
    pub(crate) fn completed(&mut self, event: TaskEvent) -> LoopControl {
        // Domain jobs never replace the resident scene or share its task epoch.
        // Process their replies even while pausing, stopping or diagnostically held.
        let event = match event {
            TaskEvent {
                epoch,
                completion: Completion::Signalled(result),
            } => {
                return self.signal_completed(epoch, result);
            }
            TaskEvent {
                epoch,
                completion: Completion::TaskPanicked,
            } if self.pending_signals.contains_key(&epoch.0) => {
                return self.signal_completed(
                    epoch,
                    Err(anyhow::anyhow!("power-button injection task panicked")),
                );
            }
            event => event,
        };
        let event = match event {
            TaskEvent {
                epoch,
                completion: Completion::RecoveredPanic(resources),
            } => {
                let task = match &self.vmm {
                    Vmm::Owned {
                        guest: Guest::Busy(Busy::Transition { task, .. }),
                    } => Some(task),
                    Vmm::Stopping(Stopping {
                        scene: Scene::Pending(task),
                        ..
                    })
                    | Vmm::ErrorHeld(HeldScene {
                        scene: Scene::Pending(task) | Scene::Detached(task),
                        ..
                    }) => Some(task),
                    _ => None,
                };
                if !task
                    .is_some_and(|task| task.epoch == epoch && task.machine == Some(resources.id))
                {
                    dispose(Completion::RecoveredPanic(resources), epoch);
                    return LoopControl::Continue;
                }
                if matches!(self.vmm, Vmm::Owned { .. }) {
                    let current =
                        std::mem::replace(&mut self.vmm, Vmm::Configuring(Default::default()));
                    self.scene(current, false);
                    self.deadline = None;
                    return self.fatal_from_resources(
                        resources,
                        anyhow::anyhow!("outer task panicked; original resource scene retained"),
                    );
                }
                TaskEvent {
                    epoch,
                    completion: Completion::RecoveredPanic(resources),
                }
            }
            event => event,
        };
        if matches!(event.completion, Completion::TaskPanicked) {
            let expected = match &self.vmm {
                Vmm::Importing(import) => import.task.epoch == event.epoch,
                Vmm::Owned {
                    guest:
                        Guest::Busy(Busy::Transition { task, .. } | Busy::SnapshotWriter { task, .. }),
                } => task.epoch == event.epoch,
                Vmm::Stopping(stop) => {
                    matches!(&stop.scene, Scene::Pending(task) if task.epoch == event.epoch)
                }
                Vmm::ErrorHeld(held) => {
                    matches!(&held.scene, Scene::Pending(task) if task.epoch == event.epoch)
                }
                _ => false,
            };
            if !expected {
                return LoopControl::Continue;
            }
            let mut facts: ExitFacts = FaultFact::Task {
                message: "outer task panicked; abandoned resource owner is reclaiming off-loop"
                    .into(),
            }
            .into();
            let allow_hold = match &self.vmm {
                Vmm::Stopping(stop) => {
                    facts = facts.merge(stop.convergence.facts().clone());
                    stop.allow_hold
                }
                Vmm::ErrorHeld(held) => {
                    facts = facts.merge(held.facts.clone());
                    true
                }
                _ => true,
            };
            let current = std::mem::replace(&mut self.vmm, Vmm::Configuring(Default::default()));
            let scene = self.scene(current, false);
            let scene = match scene {
                Scene::Pending(task) if task.epoch == event.epoch => Scene::Detached(task),
                scene => scene,
            };
            self.deadline = None;
            if allow_hold && should_error_hold(&facts, &self.policy) {
                match &scene {
                    Scene::Pending(task) | Scene::Detached(task) => task.freeze(),
                    Scene::Resident(resources) => resources.stop_handle().request_freeze(),
                    _ => {}
                }
                self.vmm = Vmm::ErrorHeld(HeldScene {
                    scene,
                    facts,
                    freeze: DiagnosticFreeze::Unconfirmed,
                });
                return LoopControl::Continue;
            }
            return LoopControl::Exit(facts);
        }
        let current = std::mem::replace(&mut self.vmm, Vmm::Configuring(Default::default()));
        match current {
            Vmm::Stopping(mut stopping) => {
                let expected =
                    matches!(&stopping.scene, Scene::Pending(task) if task.epoch == event.epoch);
                if !expected {
                    dispose(event.completion, event.epoch);
                    self.vmm = Vmm::Stopping(stopping);
                    return LoopControl::Continue;
                }
                match event.completion {
                    Completion::Reclaimed(facts, proof) => {
                        let task = match &stopping.scene {
                            Scene::Pending(task) => task,
                            _ => unreachable!(),
                        };
                        if let Some(proof) = &proof {
                            assert!(
                                proof
                                    .matches(task.machine.expect("reclaimer machine"), event.epoch)
                            );
                        }
                        stopping.convergence = stopping.convergence.record(
                            ResourceId::Task(event.epoch.0),
                            ResourceReport::Completed(facts),
                        );
                        if proof.is_some() {
                            let members = stopping.convergence.members().clone();
                            for member in members {
                                stopping.convergence = stopping.convergence.record(
                                    member,
                                    ResourceReport::Completed(ExitFacts::default()),
                                );
                            }
                            assert!(stopping.convergence.is_complete());
                        }
                        logger::debug!(
                            "reclamation awaiting {:?}, facts {:?}",
                            stopping.convergence.awaiting(),
                            stopping.convergence.facts()
                        );
                        if let Some(reports) = &mut self.reports {
                            while let Ok((id, report)) = reports.try_recv() {
                                stopping.convergence = stopping
                                    .convergence
                                    .merge_facts(ExitFacts::from_vcpu_report(id, report));
                            }
                        }
                        self.deadline = None;
                        let facts = stopping.convergence.into_facts();
                        if stopping.allow_hold && should_error_hold(&facts, &self.policy) {
                            self.vmm = Vmm::ErrorHeld(HeldScene {
                                scene: Scene::Reclaimed,
                                facts,
                                freeze: if proof.is_some() {
                                    DiagnosticFreeze::ResourcesReclaimed
                                } else {
                                    DiagnosticFreeze::ReclamationFailed
                                },
                            });
                            LoopControl::Continue
                        } else {
                            LoopControl::Exit(facts)
                        }
                    }
                    completion => {
                        let (resources, facts) = returned_resources(completion);
                        stopping.convergence = stopping.convergence.merge_facts(facts);
                        if let Some(mut resources) = resources {
                            if let Some(reports) = resources.vcpus.reports.take() {
                                self.reports = Some(reports);
                            }
                            let task = self.start_reclaimer(resources);
                            let mut members = task
                                .stops
                                .as_ref()
                                .expect("reclaimer stop capability")
                                .members
                                .clone();
                            members.insert(ResourceId::Task(task.epoch.0));
                            stopping.convergence =
                                Convergence::new(members, stopping.convergence.into_facts());
                            stopping.scene = Scene::Pending(task);
                            self.vmm = Vmm::Stopping(stopping);
                            LoopControl::Continue
                        } else {
                            self.deadline = None;
                            LoopControl::Exit(stopping.convergence.into_facts())
                        }
                    }
                }
            }
            Vmm::ErrorHeld(mut held) => {
                let recovered = matches!(&event.completion, Completion::RecoveredPanic(_));
                if matches!(&held.scene, Scene::Pending(task) if task.epoch == event.epoch)
                    || (recovered
                        && matches!(&held.scene, Scene::Detached(task) if task.epoch == event.epoch))
                {
                    match event.completion {
                        Completion::Reclaimed(facts, proof) => {
                            held.facts = held.facts.merge(facts);
                            held.scene = Scene::Reclaimed;
                            held.freeze = if proof.is_some() {
                                DiagnosticFreeze::ResourcesReclaimed
                            } else {
                                DiagnosticFreeze::ReclamationFailed
                            };
                        }
                        completion => {
                            let (resources, facts) = returned_resources(completion);
                            held.facts = held.facts.merge(facts);
                            held.scene = match resources {
                                Some(mut resources) => {
                                    if let Some(reports) = resources.vcpus.reports.take() {
                                        self.reports = Some(reports);
                                    }
                                    resources.stop_handle().request_freeze();
                                    if recovered {
                                        held.freeze = DiagnosticFreeze::Unconfirmed;
                                    }
                                    Scene::Resident(resources)
                                }
                                None => Scene::Reclaimed,
                            };
                        }
                    }
                } else {
                    dispose(event.completion, event.epoch);
                }
                self.vmm = Vmm::ErrorHeld(held);
                LoopControl::Continue
            }
            Vmm::Importing(import) if import.task.epoch == event.epoch => {
                let Completion::Imported(result) = event.completion else {
                    unreachable!()
                };
                match result {
                    Ok(mut machine) => {
                        self.attach(&mut machine);
                        if matches!(import.goal, ImportGoal::Start) {
                            self.begin_resume(machine, import.waiters);
                        } else {
                            for id in import.waiters {
                                self.replies.push((id, Ok(())));
                            }
                            self.vmm = Vmm::Owned {
                                guest: Guest::Paused(machine),
                            };
                        }
                    }
                    Err(error) => {
                        for id in import.waiters {
                            self.replies.push((id, api_error(format!("{error:#}"))));
                        }
                        self.vmm = Vmm::Configuring(import.draft);
                    }
                }
                LoopControl::Continue
            }
            Vmm::Owned {
                guest: Guest::Busy(Busy::Transition { task, waiters, .. }),
            } if task.epoch == event.epoch => {
                self.deadline = None;
                match event.completion {
                    Completion::Paused(Ok((machine, result))) => {
                        for id in waiters {
                            self.replies.push((
                                id,
                                result
                                    .as_ref()
                                    .map(|_| ())
                                    .map_err(|error| ApiError::msg(format!("{error:#}"))),
                            ));
                        }
                        self.vmm = Vmm::Owned {
                            guest: Guest::Paused(machine),
                        };
                        LoopControl::Continue
                    }
                    Completion::Paused(Err((resources, error))) => {
                        interrupted(waiters, &mut self.replies);
                        self.fatal_from_resources(resources, error)
                    }
                    Completion::Resumed(result) => {
                        match result {
                            Ok(machine) => {
                                self.vmm = Vmm::Owned {
                                    guest: Guest::Running(RunningGuest::Resident(machine)),
                                };
                                for id in waiters {
                                    self.replies.push((id, Ok(())));
                                }
                            }
                            Err((machine, error)) => {
                                self.vmm = Vmm::Owned {
                                    guest: Guest::Paused(machine),
                                };
                                for id in waiters {
                                    self.replies.push((id, api_error(format!("{error:#}"))));
                                }
                            }
                        }
                        LoopControl::Continue
                    }
                    Completion::SnapshotPrepared(result) => {
                        match result {
                            Err((machine, error)) => {
                                self.vmm = Vmm::Owned {
                                    guest: Guest::Paused(machine),
                                };
                                for id in waiters {
                                    self.replies.push((id, api_error(format!("{error:#}"))));
                                }
                            }
                            Ok((machine, record, lease)) => {
                                let task = self.ticket(&machine);
                                let goal = Arc::new(AtomicBool::new(true));
                                let writer_goal = goal.clone();
                                let (done, fence) = blocking::channel();
                                self.spawn(task.epoch, move || {
                                    let (result, proof) =
                                        crate::snapshot::write(record, lease, &writer_goal);
                                    let _ = done.send(());
                                    Completion::SnapshotWritten(result, proof)
                                });
                                self.vmm = Vmm::Owned {
                                    guest: Guest::Busy(Busy::SnapshotWriter {
                                        machine,
                                        task,
                                        fence,
                                        goal,
                                        waiters,
                                    }),
                                };
                            }
                        }
                        LoopControl::Continue
                    }
                    _ => unreachable!(),
                }
            }
            Vmm::Owned {
                guest:
                    Guest::Busy(Busy::SnapshotWriter {
                        machine,
                        task,
                        waiters,
                        ..
                    }),
            } if task.epoch == event.epoch => {
                let Completion::SnapshotWritten(result, proof) = event.completion else {
                    unreachable!()
                };
                let machine = match machine.finish_snapshot(proof) {
                    Ok(machine) => machine,
                    Err((resources, error)) => {
                        interrupted(waiters, &mut self.replies);
                        return self.fatal_from_resources(resources, error);
                    }
                };
                for id in waiters {
                    self.replies.push((
                        id,
                        result
                            .as_ref()
                            .map(|_| ())
                            .map_err(|error| ApiError::msg(format!("{error:#}"))),
                    ));
                }
                self.vmm = Vmm::Owned {
                    guest: Guest::Paused(machine),
                };
                LoopControl::Continue
            }
            current => {
                dispose(event.completion, event.epoch);
                self.vmm = current;
                LoopControl::Continue
            }
        }
    }
    fn fatal_from_resources(&mut self, resources: Resources, error: anyhow::Error) -> LoopControl {
        let facts = FaultFact::Task {
            message: format!("{error:#}"),
        }
        .into();
        if should_error_hold(&facts, &self.policy) {
            resources.stop_handle().request_freeze();
            self.vmm = Vmm::ErrorHeld(HeldScene {
                scene: Scene::Resident(resources),
                facts,
                freeze: DiagnosticFreeze::Unconfirmed,
            });
            LoopControl::Continue
        } else {
            let task = self.start_reclaimer(resources);
            self.stop_deadline(task.epoch);
            let mut members = task
                .stops
                .as_ref()
                .expect("reclaimer stop capability")
                .members
                .clone();
            members.insert(ResourceId::Task(task.epoch.0));
            self.vmm = Vmm::Stopping(Stopping {
                convergence: Convergence::new(members, facts),
                scene: Scene::Pending(task),
                allow_hold: true,
            });
            LoopControl::Continue
        }
    }
}
fn returned_resources(completion: Completion) -> (Option<Resources>, ExitFacts) {
    match completion {
        Completion::Imported(Ok(machine)) => (Some(machine.into_resources()), ExitFacts::default()),
        Completion::SnapshotPrepared(Ok((machine, _, _))) => {
            (Some(machine.into_resources()), ExitFacts::default())
        }
        Completion::SnapshotPrepared(Err((machine, _))) => {
            (Some(machine.into_resources()), ExitFacts::default())
        }
        Completion::Paused(Ok((machine, result))) => {
            let facts = match result {
                Ok(()) => ExitFacts::default(),
                Err(error) => FaultFact::Backend {
                    id: "pause".into(),
                    message: format!("{error:#}"),
                }
                .into(),
            };
            (Some(machine.into_resources()), facts)
        }
        Completion::Imported(Err(error)) => (
            None,
            FaultFact::Task {
                message: format!("{error:#}"),
            }
            .into(),
        ),
        Completion::Paused(Err((resources, error))) => {
            let facts = if error.is::<crate::vcpu::ParkInterrupted>() {
                ExitFacts::default()
            } else {
                FaultFact::Task {
                    message: format!("{error:#}"),
                }
                .into()
            };
            (Some(resources), facts)
        }
        Completion::Resumed(Ok(machine)) => (Some(machine.into_resources()), ExitFacts::default()),
        Completion::Resumed(Err((machine, _))) => {
            (Some(machine.into_resources()), ExitFacts::default())
        }
        Completion::Signalled(_) | Completion::SnapshotWritten(_, _) => {
            (None, ExitFacts::default())
        }
        Completion::SceneReturned(resources) => (Some(resources), ExitFacts::default()),
        Completion::RecoveredPanic(resources) => (
            Some(resources),
            FaultFact::Task {
                message: "outer task panicked; original resource scene retained".into(),
            }
            .into(),
        ),
        Completion::Reclaimed(facts, _) => (None, facts),
        Completion::TaskPanicked => (
            None,
            FaultFact::Task {
                message: "outer task panicked".into(),
            }
            .into(),
        ),
    }
}
fn dispose(completion: Completion, epoch: OperationEpoch) {
    let (resources, facts) = returned_resources(completion);
    if let Some(resources) = resources {
        std::thread::spawn(move || {
            let (teardown, _) = resources.reclaim(epoch);
            logger::error_unlimited!("detached task reclaimed: {:?}", facts.merge(teardown));
        });
    }
}
