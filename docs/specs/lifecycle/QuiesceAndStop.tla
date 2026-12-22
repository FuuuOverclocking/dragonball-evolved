--------------------------- MODULE QuiesceAndStop ---------------------------
(* Quiesce (Pausing -> Paused), Resume (including abort from Pausing) and      *)
(* Stopping convergence between vmm-main, N vCPU threads and M device Workers, *)
(* with memory retire (docs/drafts/lifecycle-concurrency.md section 7).        *)
(*                                                                             *)
(* With Workers = {} and Retires = {} this is the vCPU part alone.             *)
(* See docs/specs/lifecycle/README.md for variable/action mappings and results. *)
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS
  Vcpus,                \* vCPU thread identities
  Waiters,              \* identities of Pause requests (each is sent at most once)
  Workers,              \* device Workers, one per device
  Retires,              \* identities of memory retires (each is started at most once)
  MaxFrags,             \* maximum userspace I/O fragments of one instruction
  MaxResumes,           \* bound on Resume requests sent by the environment
  StopRequests,         \* the requests of these kinds that the environment sends, once each
  \* Variant switches. All TRUE / "Report" is the protocol of LC section 4.
  ConvergeLoop,         \* FALSE: one re-entry after a kick, then read RunTarget (negative a)
  ServeSlowInPausing,   \* FALSE: vmm-main stops serving slow exits while Pausing (negative a)
  CheckEpoch,           \* FALSE: vmm-main counts Parked reports of any epoch
  TimeoutPolicy,        \* "Report" | "Resume" | "Stop": Pausing waiter timeout (negative c)
  AbortRepliesWaiters,  \* FALSE: Resume abort drops the remaining waiters (negative e)
  RejectPowerOffInBusy, \* FALSE: PowerOffVm is accepted while Pausing (negative f)
  FairStoppingTimeout,  \* FALSE: the stopping timer may never fire (liveness without it)
  FairWorkers,          \* FALSE: a Worker may hang for good, e.g. in host storage
  LendInPausing,        \* TRUE: DRIVER_OK while Pausing lends the Core (negative b)
  IdleAnswersRevoke,    \* FALSE: a Worker without its Core ignores Revoke (negative d)
  RelendLateCore,       \* FALSE: a Core that arrives after an abort stays at vmm-main
  ScanOnActivate,       \* FALSE: an activated Worker waits for the doorbell first
  ExitWaitsForCore,     \* FALSE: Exit is sent although a Core is on its way back
  PauseWaitsForRetires, \* FALSE: Stage 1 ignores retires in flight
  DeadWorkerRevokes     \* FALSE: a retire keeps waiting for a Worker that is gone

ASSUME MaxFrags \in Nat \ {0} /\ MaxResumes \in Nat
ASSUME StopRequests \subseteq {"PowerOff", "Shutdown", "Signal"}
ASSUME TimeoutPolicy \in {"Report", "Resume", "Stop"}
ASSUME {ConvergeLoop, ServeSlowInPausing, CheckEpoch, AbortRepliesWaiters,
        RejectPowerOffInBusy, FairStoppingTimeout, FairWorkers, LendInPausing,
        IdleAnswersRevoke, RelendLateCore, ScanOnActivate, ExitWaitsForCore,
        PauseWaitsForRetires, DeadWorkerRevokes} \subseteq BOOLEAN

\* Every Pausing round consumes a fresh Pause request, so epochs are bounded.
MaxEpoch == Cardinality(Waiters)

(* ---------------- RunTarget values and vCPU -> vmm-main messages ---------------- *)

RunT == [k |-> "Run", e |-> 0]
ExitT == [k |-> "Exit", e |-> 0]
ParkT(e) == [k |-> "Park", e |-> e]
Targets == {RunT, ExitT} \cup {ParkT(e) : e \in 1..MaxEpoch}

Msg(t, e) == [t |-> t, e |-> e]
Msgs == {Msg("Slow", 0), Msg("Stop", 0), Msg("Exited", 0)}
          \cup {Msg("Parked", e) : e \in 1..MaxEpoch}

\* vmm-main -> Worker commands. "ExitWith" carries the Core or backend that vmm-main had, so
\* that the Worker can flush it. Only Revoke uses i.
None == "None"
Cmd(t) == [t |-> t, i |-> None]
RevokeCmd(i) == [t |-> "Revoke", i |-> i]
Cmds == {Cmd(t) : t \in {"Activate", "Return", "Exit", "ExitWith"}}
          \cup {RevokeCmd(i) : i \in Retires}

\* Worker -> vmm-main reports.
Rep(t) == [t |-> t, i |-> None]
RetireRep(t, i) == [t |-> t, i |-> i]
Reps == {Rep(t) : t \in {"Core", "Failed", "Exited"}}
          \cup {RetireRep(t, i) : t \in {"Retire", "Revoked"}, i \in Retires}

\* Exit causes merged into ExitFacts. "PauseTimeout" only appears in negative c.
Causes == {"ShutdownVmm", "Signal", "PowerOff", "Guest", "PauseTimeout", "StoppingTimeout"}

VARIABLES
  \* vmm-main
  vm,           \* "Running" | "Pausing" | "Paused" | "Stopping" | "Exited"
  epoch,        \* park_epoch of the current or last Pausing round
  target,       \* target[v]: per-vCPU RunTarget slot (written only by vmm-main)
  kickPending,  \* kickPending[v]: VcpuKicker::kick() sent, signal not yet delivered
  parkedSeen,   \* vCPUs whose Parked(epoch) report vmm-main has consumed this round
  exitedSeen,   \* vCPUs whose Exited report vmm-main has consumed
  facts,        \* ExitFacts: set of merged exit causes
  exitKind,     \* "None" | "AllExited" | "TimedOut": how Stopping finished
  unmapped,     \* HostMemory has been munmapped
  \* vCPU threads
  vs,           \* "InGuest" | "SlowPending" | "Interrupted" | "Parked" | "Held" | "Exited"
  ie,           \* kvm_run.immediate_exit (0 or 1)
  frags,        \* fragments of the current instruction still to be exited after this one
  parkedAt,     \* epoch read from Park(epoch) when the vCPU parked (0 when not parked)
  slowReplied,  \* the single-slot reply to the in-flight slow exit has been written
  chan,         \* chan[v]: FIFO of reports from vCPU v to vmm-main (VcpuReport)
  \* devices, as vmm-main sees them
  dev,          \* dev[m]: "Off" | "On" (DRIVER_OK) | "Resetting" | "Failed" (needs a reset)
  held,         \* held[m]: what vmm-main has of the device: "Backend" | "Core" | "None" (the
                \* Worker has it, or it is in a channel) | "Lost" (with a Worker that panicked)
  returning,    \* returning[m]: Return was sent and the Core has not arrived yet
  \* Workers
  ws,           \* "Idle" (without the Core) | "Active" (top of its loop) | "Busy" (online, or
                \* with leases and I/O in flight) | "Asleep" (waits for doorbell, command or
                \* input) | "Failed" (the driver broke the rules; only takes commands)
                \* | "Flushed" | "Bare" (exited with / without the backend) | "Panicked"
  cmd,          \* cmd[m]: FIFO of commands
  rep,          \* rep[m]: FIFO of reports
  work,         \* work[m]: the guest has made requests available that are not served yet
  bell,         \* bell[m]: the doorbell eventfd is signalled
  \* memory retire
  retire,       \* retire[i]: "Unused" | "Asked" (Worker told vmm-main) | "Waiting" (new view
                \* published) | "Clear" (grace period and leases are over) | "Done"
  revoking,     \* revoking[i]: Workers that still have to revoke their projection
  \* requests and replies (C9)
  wStatus,      \* Pause request w: "Unsent" | "Waiting" | "Done"
  wReplies,     \* number of replies sent through w's ReplyToken
  sent,         \* requests of other kinds the environment has sent
  replied       \* replies vmm-main has sent to them

ctlVars == <<vm, epoch, target, kickPending, parkedSeen, exitedSeen, facts, exitKind, unmapped>>
vcpuVars == <<vs, ie, frags, parkedAt, slowReplied, chan>>
waiterVars == <<wStatus, wReplies>>
reqVars == <<sent, replied>>
\* What vmm-main does to Workers when it changes the state of the VM.
lendVars == <<held, returning, cmd>>
threadVars == <<ws, rep, work, bell>>
memVars == <<retire, revoking>>
ioVars == <<dev, lendVars, threadVars, memVars>>
vars == <<ctlVars, vcpuVars, waiterVars, reqVars, ioVars>>

ReqKinds == {"Resume", "PowerOff", "Shutdown", "Signal"}
Budget == [k \in ReqKinds |-> IF k = "Resume" THEN MaxResumes
                             ELSE IF k \in StopRequests THEN 1 ELSE 0]

TypeOK ==
  /\ vm \in {"Running", "Pausing", "Paused", "Stopping", "Exited"}
  /\ epoch \in 0..MaxEpoch
  /\ target \in [Vcpus -> Targets]
  /\ kickPending \in [Vcpus -> BOOLEAN]
  /\ parkedSeen \subseteq Vcpus /\ exitedSeen \subseteq Vcpus \cup Workers
  /\ facts \subseteq Causes
  /\ exitKind \in {"None", "AllExited", "TimedOut"}
  /\ unmapped \in BOOLEAN
  /\ vs \in [Vcpus -> {"InGuest", "SlowPending", "Interrupted", "Parked", "Held", "Exited"}]
  /\ ie \in [Vcpus -> {0, 1}]
  /\ frags \in [Vcpus -> 0..(MaxFrags - 1)]
  /\ parkedAt \in [Vcpus -> 0..MaxEpoch]
  /\ slowReplied \in [Vcpus -> BOOLEAN]
  /\ \A v \in Vcpus : Len(chan[v]) <= 2 * MaxEpoch + 3
                     /\ \A i \in 1..Len(chan[v]) : chan[v][i] \in Msgs
  /\ wStatus \in [Waiters -> {"Unsent", "Waiting", "Done"}]
  /\ wReplies \in [Waiters -> 0..2]
  /\ sent \in [ReqKinds -> Nat] /\ replied \in [ReqKinds -> Nat]
  /\ dev \in [Workers -> {"Off", "On", "Resetting", "Failed"}]
  /\ held \in [Workers -> {"Backend", "Core", "None", "Lost"}]
  /\ returning \in [Workers -> BOOLEAN]
  /\ ws \in [Workers -> {"Idle", "Active", "Busy", "Asleep", "Failed", "Flushed", "Bare",
                          "Panicked"}]
  /\ \A m \in Workers :
       /\ \A i \in 1..Len(cmd[m]) : cmd[m][i] \in Cmds
       /\ \A i \in 1..Len(rep[m]) : rep[m][i] \in Reps
       \* A Worker never blocks on its report channel: Failed, Core and Exited, and two for
       \* each retire (worker.rs REPORTS_PER_WORKER).
       /\ Len(rep[m]) <= 3 + 2 * Cardinality(Retires)
  /\ work \in [Workers -> BOOLEAN] /\ bell \in [Workers -> BOOLEAN]
  /\ retire \in [Retires -> {"Unused", "Asked", "Waiting", "Clear", "Done"}]
  /\ revoking \in [Retires -> SUBSET Workers]

\* The spec starts after a synchronous build: the machine runs, every vCPU is in KVM_RUN, and
\* no driver has set up its device yet.
Init ==
  /\ vm = "Running"
  /\ epoch = 0
  /\ target = [v \in Vcpus |-> RunT]
  /\ kickPending = [v \in Vcpus |-> FALSE]
  /\ parkedSeen = {}
  /\ exitedSeen = {}
  /\ facts = {}
  /\ exitKind = "None"
  /\ unmapped = FALSE
  /\ vs = [v \in Vcpus |-> "InGuest"]
  /\ ie = [v \in Vcpus |-> 0]
  /\ frags = [v \in Vcpus |-> 0]
  /\ parkedAt = [v \in Vcpus |-> 0]
  /\ slowReplied = [v \in Vcpus |-> FALSE]
  /\ chan = [v \in Vcpus |-> <<>>]
  /\ wStatus = [w \in Waiters |-> "Unsent"]
  /\ wReplies = [w \in Waiters |-> 0]
  /\ sent = [k \in ReqKinds |-> 0]
  /\ replied = [k \in ReqKinds |-> 0]
  /\ dev = [m \in Workers |-> "Off"]
  /\ held = [m \in Workers |-> "Backend"]
  /\ returning = [m \in Workers |-> FALSE]
  /\ ws = [m \in Workers |-> "Idle"]
  /\ cmd = [m \in Workers |-> <<>>]
  /\ rep = [m \in Workers |-> <<>>]
  /\ work = [m \in Workers |-> FALSE]
  /\ bell = [m \in Workers |-> FALSE]
  /\ retire = [i \in Retires |-> "Unused"]
  /\ revoking = [i \in Retires |-> {}]

Live == vm # "Exited"   \* once vmm-main exits, the process (and every thread) is gone

Send(v, m) == chan' = [chan EXCEPT ![v] = Append(@, m)]
Pop(v) == chan' = [chan EXCEPT ![v] = Tail(@)]
Report(m, r) == rep' = [rep EXCEPT ![m] = Append(@, r)]
PopRep(m) == rep' = [rep EXCEPT ![m] = Tail(@)]

(* ---------------- vmm-main helpers ---------------- *)

\* Reply to every remaining waiter, each exactly once. The reply kind (Ok, PauseTimedOut,
\* PauseAborted, InterruptedByShutdown, rejected) is not a variable: no step reads it.
ReplyWaiting(kind) ==
  /\ wStatus' = [w \in Waiters |-> IF wStatus[w] = "Waiting" THEN "Done" ELSE wStatus[w]]
  /\ wReplies' = [w \in Waiters |-> IF wStatus[w] = "Waiting" THEN wReplies[w] + 1 ELSE wReplies[w]]

\* Ask for every Core that is out. A Return that is still unanswered, from a reset or from a
\* pause that was aborted, is not repeated, so a Worker has at most one.
ReturnAll ==
  /\ cmd' = [m \in Workers |-> IF held[m] = "None" /\ ~returning[m]
                                 THEN Append(cmd[m], Cmd("Return")) ELSE cmd[m]]
  /\ returning' = [m \in Workers |-> held[m] = "None"]
  /\ UNCHANGED held

\* Lend out every Core that vmm-main holds, unless the device waits for a reset. Cores that are
\* still on their way are lent again when they arrive (RecvCore).
LendAll ==
  LET lend(m) == held[m] = "Core" /\ dev[m] = "On"
  IN /\ cmd' = [m \in Workers |-> IF lend(m) THEN Append(cmd[m], Cmd("Activate")) ELSE cmd[m]]
     /\ held' = [m \in Workers |-> IF lend(m) THEN "None" ELSE held[m]]
     /\ UNCHANGED returning

\* Have every Worker exit, together with what vmm-main holds of its device, because only a
\* Worker may block on a flush. If the Core is on its way back, RecvCore sends the Exit.
ExitAll ==
  LET now(m) == held[m] # "Lost" /\ (~returning[m] \/ ~ExitWaitsForCore)
      has(m) == held[m] \in {"Backend", "Core"}
  IN /\ cmd' = [m \in Workers |-> IF now(m)
                                    THEN Append(cmd[m], Cmd(IF has(m) THEN "ExitWith" ELSE "Exit"))
                                    ELSE cmd[m]]
     /\ held' = [m \in Workers |-> IF has(m) THEN "None" ELSE held[m]]
     /\ UNCHANGED returning

\* Merge an exit cause; from Running/Pausing/Paused preempt into Stopping (LC 4.3):
\* every RunTarget becomes Exit (parked vCPUs are never resumed first), live vCPUs are
\* kicked, Workers are told to exit, and every remaining waiter is answered
\* InterruptedByShutdown. No retire starts from here on, and those in flight are dropped.
StopWith(cause) ==
  /\ facts' = facts \cup {cause}
  /\ IF vm \in {"Running", "Pausing", "Paused"}
       THEN /\ vm' = "Stopping"
            /\ target' = [v \in Vcpus |-> ExitT]
            /\ kickPending' = [v \in Vcpus |-> kickPending[v] \/ vs[v] # "Exited"]
            /\ parkedSeen' = {}
            /\ ReplyWaiting("Interrupted")
            /\ ExitAll
       ELSE UNCHANGED <<vm, target, kickPending, parkedSeen, waiterVars, lendVars>>

InFlight(i) == retire[i] \in {"Waiting", "Clear"}

\* Stage 1 completion: every vCPU is parked, no Core is out (that of a Worker that panicked is
\* gone), and no retire is in flight.
AllCoresHome == \A m \in Workers : held[m] # "None"
Stage1Complete ==
  /\ parkedSeen = Vcpus
  /\ AllCoresHome
  /\ PauseWaitsForRetires => \A i \in Retires : ~InFlight(i)

\* Write Park(epoch + 1) to every slot, kick every vCPU, and ask for every Core.
StartPausing ==
  /\ vm' = "Pausing"
  /\ epoch' = epoch + 1
  /\ target' = [v \in Vcpus |-> ParkT(epoch + 1)]
  /\ kickPending' = [v \in Vcpus |-> vs[v] # "Exited"]
  /\ parkedSeen' = {}
  /\ ReturnAll

\* Resume from Paused, or abort from Pausing: lend the Cores, then every slot becomes Run. Parked vCPUs are woken
\* through the slot's condvar; vCPUs still converging read Run at their next EINTR.
ResumeAll ==
  /\ vm' = "Running"
  /\ target' = [v \in Vcpus |-> RunT]
  /\ parkedSeen' = {}
  /\ LendAll

Reply(k) == replied' = [replied EXCEPT ![k] = @ + 1]
SendReq(k) == /\ sent[k] < Budget[k]
              /\ sent' = [sent EXCEPT ![k] = @ + 1]

(* ---------------- Environment: API requests, host signal ---------------- *)

ReqPause(w) ==
  /\ Live
  /\ wStatus[w] = "Unsent"
  /\ CASE vm = "Running" ->
            /\ StartPausing
            /\ wStatus' = [wStatus EXCEPT ![w] = "Waiting"]
            /\ UNCHANGED <<wReplies, exitedSeen, facts, exitKind, unmapped>>
       [] vm = "Pausing" ->
            \* Join the current round as a new waiter with its own deadline.
            /\ wStatus' = [wStatus EXCEPT ![w] = "Waiting"]
            /\ UNCHANGED <<wReplies, ctlVars, lendVars>>
       [] vm \in {"Paused", "Stopping"} ->
            \* Answered at once: Ok when already Paused, rejected while Stopping.
            /\ wStatus' = [wStatus EXCEPT ![w] = "Done"]
            /\ wReplies' = [wReplies EXCEPT ![w] = @ + 1]
            /\ UNCHANGED <<ctlVars, lendVars>>
  /\ UNCHANGED <<vcpuVars, reqVars, dev, threadVars, memVars>>

ReqResume ==
  /\ Live
  /\ SendReq("Resume")
  /\ Reply("Resume")
  /\ CASE vm = "Paused" ->
            /\ ResumeAll
            /\ UNCHANGED <<epoch, kickPending, exitedSeen, facts, exitKind, unmapped, waiterVars>>
       [] vm = "Pausing" ->
            \* Explicit abort (LC 4.1 item 6 (c)): Stage 1 is fully reversible.
            /\ ResumeAll
            /\ IF AbortRepliesWaiters
                 THEN ReplyWaiting("Aborted")
                 ELSE \* Negative e: the remaining ReplyTokens are dropped unanswered.
                      /\ wStatus' = [w \in Waiters |->
                                       IF wStatus[w] = "Waiting" THEN "Done" ELSE wStatus[w]]
                      /\ UNCHANGED wReplies
            /\ UNCHANGED <<epoch, kickPending, exitedSeen, facts, exitKind, unmapped>>
       [] vm \in {"Running", "Stopping"} ->
            \* Answered at once (no-op or rejected); nothing changes.
            UNCHANGED <<ctlVars, waiterVars, lendVars>>
  /\ UNCHANGED <<vcpuVars, dev, threadVars, memVars>>

ReqPowerOff ==
  /\ Live
  /\ SendReq("PowerOff")
  /\ Reply("PowerOff")
  /\ IF vm \in {"Running", "Paused"} \/ (vm = "Pausing" /\ ~RejectPowerOffInBusy)
       THEN StopWith("PowerOff")
       ELSE \* Admission: Err(Busy) in Pausing, not-now in Stopping; nothing changes.
            UNCHANGED <<vm, target, kickPending, parkedSeen, facts, waiterVars, lendVars>>
  /\ UNCHANGED <<epoch, exitedSeen, exitKind, unmapped, vcpuVars, dev, threadVars, memVars>>

\* ShutdownVmm request and host signal preempt from any live state (no admission).
ReqShutdownVmm ==
  /\ Live
  /\ SendReq("Shutdown")
  /\ Reply("Shutdown")
  /\ StopWith("ShutdownVmm")
  /\ UNCHANGED <<epoch, exitedSeen, exitKind, unmapped, vcpuVars, dev, threadVars, memVars>>

HostSignal ==
  /\ Live
  /\ SendReq("Signal")
  /\ StopWith("Signal")
  /\ UNCHANGED <<replied, epoch, exitedSeen, exitKind, unmapped, vcpuVars, dev, threadVars, memVars>>

(* ---------------- Guest behavior (not fair) ---------------- *)

\* The guest executes an instruction that exits to userspace in k fragments
\* (cross-page MMIO: k = 2). The first fragment is forwarded as a slow exit.
GuestSlowExit(v) ==
  /\ Live
  /\ vs[v] = "InGuest" /\ ie[v] = 0
  /\ \E k \in 1..MaxFrags : frags' = [frags EXCEPT ![v] = k - 1]
  /\ vs' = [vs EXCEPT ![v] = "SlowPending"]
  /\ Send(v, Msg("Slow", 0))
  /\ UNCHANGED <<ie, parkedAt, slowReplied, ctlVars, waiterVars, reqVars, ioVars>>

\* Triple fault, ACPI S5, reset (RebootPolicy::Exit), crash, internal error: reported as a
\* fact; the vCPU then waits for RunTarget::Exit (vcpu/thread.rs wait_for_exit).
GuestExit(v) ==
  /\ Live
  /\ vs[v] = "InGuest" /\ ie[v] = 0
  /\ vs' = [vs EXCEPT ![v] = "Held"]
  /\ Send(v, Msg("Stop", 0))
  /\ UNCHANGED <<ie, frags, parkedAt, slowReplied, ctlVars, waiterVars, reqVars, ioVars>>

\* The driver makes requests available and rings the doorbell, which KVM turns into a signal on
\* an eventfd (ioeventfd). A doorbell that arrives at vmm-main instead does the same.
GuestNotify(v, m) ==
  /\ Live
  /\ vs[v] = "InGuest" /\ ie[v] = 0
  /\ dev[m] = "On"
  /\ work' = [work EXCEPT ![m] = TRUE]
  /\ bell' = [bell EXCEPT ![m] = TRUE]
  /\ UNCHANGED <<ctlVars, vcpuVars, waiterVars, reqVars, dev, lendVars, ws, rep, memVars>>

(* ---------------- vCPU thread (single convergence loop, LC 2.2) ---------------- *)

\* The kick signal handler sets immediate_exit = 1 whatever the thread is doing.
DeliverKick(v) ==
  /\ Live
  /\ kickPending[v]
  /\ kickPending' = [kickPending EXCEPT ![v] = FALSE]
  /\ ie' = IF vs[v] = "Exited" THEN ie ELSE [ie EXCEPT ![v] = 1]
  /\ UNCHANGED <<vm, epoch, target, parkedSeen, exitedSeen, facts, exitKind, unmapped,
                 vs, frags, parkedAt, slowReplied, chan, waiterVars, reqVars, ioVars>>

\* KVM_RUN returns EINTR (kick in guest, or immediate_exit already set at entry);
\* KvmVcpu::run clears immediate_exit only here.
Interrupt(v) ==
  /\ Live
  /\ vs[v] = "InGuest" /\ ie[v] = 1
  /\ vs' = [vs EXCEPT ![v] = "Interrupted"]
  /\ ie' = [ie EXCEPT ![v] = 0]
  /\ UNCHANGED <<frags, parkedAt, slowReplied, chan, ctlVars, waiterVars, reqVars, ioVars>>

\* The reply arrived; re-enter KVM_RUN, which first completes the userspace I/O.
\* Remaining fragments are exited without checking immediate_exit; only after the last one
\* does a set immediate_exit yield EINTR.
Reenter(v) ==
  /\ Live
  /\ vs[v] = "SlowPending" /\ slowReplied[v]
  /\ slowReplied' = [slowReplied EXCEPT ![v] = FALSE]
  /\ IF frags[v] > 0
       THEN IF ConvergeLoop \/ ie[v] = 0
              THEN /\ frags' = [frags EXCEPT ![v] = @ - 1]
                   /\ Send(v, Msg("Slow", 0))
                   /\ UNCHANGED <<vs, ie>>
              ELSE \* Negative a (Cloud Hypervisor B5): after a kick, one re-entry is assumed
                   \* to converge; the next fragment is dropped and RunTarget is read with the
                   \* instruction half done.
                   /\ vs' = [vs EXCEPT ![v] = "Interrupted"]
                   /\ UNCHANGED <<frags, ie, chan>>
       ELSE /\ vs' = [vs EXCEPT ![v] = IF ie[v] = 1 THEN "Interrupted" ELSE "InGuest"]
            /\ ie' = [ie EXCEPT ![v] = 0]
            /\ UNCHANGED <<frags, chan>>
  /\ UNCHANGED <<parkedAt, ctlVars, waiterVars, reqVars, ioVars>>

\* Act on the current RunTarget: continue, park and report Parked(epoch), or exit.
Dispatch(v) ==
  CASE target[v].k = "Run" ->
         /\ vs' = [vs EXCEPT ![v] = "InGuest"]
         /\ parkedAt' = [parkedAt EXCEPT ![v] = 0]
         /\ UNCHANGED chan
    [] target[v].k = "Park" ->
         /\ vs' = [vs EXCEPT ![v] = "Parked"]
         /\ parkedAt' = [parkedAt EXCEPT ![v] = target[v].e]
         /\ Send(v, Msg("Parked", target[v].e))
    [] target[v].k = "Exit" ->
         /\ vs' = [vs EXCEPT ![v] = "Exited"]
         /\ parkedAt' = [parkedAt EXCEPT ![v] = 0]
         /\ Send(v, Msg("Exited", 0))

\* RunTarget is read only after EINTR.
ReadTarget(v) ==
  /\ Live
  /\ vs[v] = "Interrupted"
  /\ Dispatch(v)
  /\ UNCHANGED <<ie, frags, slowReplied, ctlVars, waiterVars, reqVars, ioVars>>

\* A parked vCPU sleeps on the slot's condvar until RunTarget # Park(parkedAt).
Wake(v) ==
  /\ Live
  /\ vs[v] = "Parked"
  /\ target[v] # ParkT(parkedAt[v])
  /\ Dispatch(v)
  /\ UNCHANGED <<ie, frags, slowReplied, ctlVars, waiterVars, reqVars, ioVars>>

\* After reporting a guest exit the vCPU only waits for Exit.
HeldExit(v) ==
  /\ Live
  /\ vs[v] = "Held"
  /\ target[v] = ExitT
  /\ vs' = [vs EXCEPT ![v] = "Exited"]
  /\ Send(v, Msg("Exited", 0))
  /\ UNCHANGED <<ie, frags, parkedAt, slowReplied, ctlVars, waiterVars, reqVars, ioVars>>

(* ---------------- vmm-main: consume reports (one top-level select! step each) ---------------- *)

Head1(v, t) == chan[v] # <<>> /\ Head(chan[v]).t = t

\* The driver writes DRIVER_OK. The Core is lent out unless the VM is being paused (LC 4.1
\* item 4); then it stays at vmm-main until Resume.
DriverOk(m) ==
  /\ dev[m] = "Off" /\ vm \in {"Running", "Pausing"}
  /\ CASE held[m] = "Lost" ->
            /\ dev' = [dev EXCEPT ![m] = "Failed"]
            /\ UNCHANGED lendVars
       [] held[m] = "Backend" ->
            /\ dev' = [dev EXCEPT ![m] = "On"]
            /\ IF vm = "Running" \/ LendInPausing
                 THEN /\ held' = [held EXCEPT ![m] = "None"]
                      /\ cmd' = [cmd EXCEPT ![m] = Append(@, Cmd("Activate"))]
                 ELSE /\ held' = [held EXCEPT ![m] = "Core"]
                      /\ UNCHANGED cmd
            /\ UNCHANGED returning
  /\ UNCHANGED work

\* The driver resets the device. If the Core is out, the reset ends when it is back; the driver
\* reads a nonzero status until then. A Return that is on its way already serves for this too.
DriverReset(m) ==
  /\ dev[m] \in {"On", "Failed"} /\ vm \in {"Running", "Pausing"}
  /\ work' = [work EXCEPT ![m] = FALSE]
  /\ IF held[m] = "None"
       THEN /\ dev' = [dev EXCEPT ![m] = "Resetting"]
            /\ returning' = [returning EXCEPT ![m] = TRUE]
            /\ cmd' = IF returning[m] THEN cmd
                        ELSE [cmd EXCEPT ![m] = Append(@, Cmd("Return"))]
            /\ UNCHANGED held
       ELSE /\ dev' = [dev EXCEPT ![m] = "Off"]
            /\ held' = [held EXCEPT ![m] = IF @ = "Core" THEN "Backend" ELSE @]
            /\ UNCHANGED <<returning, cmd>>

\* Serve a slow exit and write the single-slot reply. The access itself may be a guest exit
\* (ACPI S5 or reset port); the stop is applied before replying (machine/run.rs on_report).
ServeSlow(v) ==
  /\ Live
  /\ Head1(v, "Slow")
  /\ ServeSlowInPausing \/ vm # "Pausing"
  /\ Pop(v)
  /\ slowReplied' = [slowReplied EXCEPT ![v] = TRUE]
  /\ \/ UNCHANGED <<vm, target, kickPending, parkedSeen, facts, waiterVars, dev, lendVars, work>>
     \/ StopWith("Guest") /\ UNCHANGED <<dev, work>>
     \/ /\ \E m \in Workers : DriverOk(m) \/ DriverReset(m)
        /\ UNCHANGED <<vm, target, kickPending, parkedSeen, facts, waiterVars>>
  /\ UNCHANGED <<vs, ie, frags, parkedAt, epoch, exitedSeen, exitKind, unmapped, reqVars,
                 ws, rep, bell, memVars>>

\* Parked reports from another round are stale and ignored.
RecvParked(v) ==
  /\ Live
  /\ Head1(v, "Parked")
  /\ Pop(v)
  /\ parkedSeen' = IF vm = "Pausing" /\ (Head(chan[v]).e = epoch \/ ~CheckEpoch)
                     THEN parkedSeen \cup {v} ELSE parkedSeen
  /\ UNCHANGED <<vm, epoch, target, kickPending, exitedSeen, facts, exitKind, unmapped,
                 vs, ie, frags, parkedAt, slowReplied, waiterVars, reqVars, ioVars>>

RecvStop(v) ==
  /\ Live
  /\ Head1(v, "Stop")
  /\ Pop(v)
  /\ StopWith("Guest")
  /\ UNCHANGED <<epoch, exitedSeen, exitKind, unmapped, vs, ie, frags, parkedAt, slowReplied, reqVars,
                 dev, threadVars, memVars>>

\* An executor (vCPU or Worker) is gone. The last one in Stopping mints AllExited: drop devices
\* and KvmVm, then munmap HostMemory, then exit.
ExecutorExited(x) ==
  /\ exitedSeen' = exitedSeen \cup {x}
  /\ IF vm = "Stopping" /\ exitedSeen' = Vcpus \cup Workers
       THEN /\ vm' = "Exited"
            /\ exitKind' = "AllExited"
            /\ unmapped' = TRUE
       ELSE UNCHANGED <<vm, exitKind, unmapped>>

\* The thread's drop guard sent Exited, so join() returns at once.
RecvExited(v) ==
  /\ Live
  /\ Head1(v, "Exited")
  /\ Pop(v)
  /\ ExecutorExited(v)
  /\ UNCHANGED <<epoch, target, kickPending, parkedSeen, facts,
                 vs, ie, frags, parkedAt, slowReplied, waiterVars, reqVars, ioVars>>

HeadRep(m, t) == rep[m] # <<>> /\ Head(rep[m]).t = t

\* A Core arrives, always because of a Return. What it is for depends on the state of now, not
\* on why it was asked for.
RecvCore(m) ==
  /\ Live
  /\ HeadRep(m, "Core")
  /\ PopRep(m)
  /\ returning' = [returning EXCEPT ![m] = FALSE]
  /\ CASE vm = "Stopping" ->
            \* This is what ExitAll waited for.
            /\ cmd' = IF ExitWaitsForCore
                        THEN [cmd EXCEPT ![m] = Append(@, Cmd("ExitWith"))] ELSE cmd
            /\ UNCHANGED <<held, dev>>
       [] vm # "Stopping" /\ dev[m] = "Resetting" ->
            /\ held' = [held EXCEPT ![m] = "Backend"]
            /\ dev' = [dev EXCEPT ![m] = "Off"]
            /\ UNCHANGED cmd
       [] vm = "Running" /\ dev[m] = "On" /\ RelendLateCore ->
            \* The pause that asked for it was aborted.
            /\ cmd' = [cmd EXCEPT ![m] = Append(@, Cmd("Activate"))]
            /\ UNCHANGED <<held, dev>>
       [] OTHER ->
            /\ held' = [held EXCEPT ![m] = "Core"]
            /\ UNCHANGED <<cmd, dev>>
  /\ UNCHANGED <<ctlVars, vcpuVars, waiterVars, reqVars, ws, work, bell, memVars>>

\* The driver broke the rules. The Worker keeps the Core, so that every Core that arrives was
\* asked for.
RecvFailed(m) ==
  /\ Live
  /\ HeadRep(m, "Failed")
  /\ PopRep(m)
  /\ dev' = [dev EXCEPT ![m] = IF @ = "On" THEN "Failed" ELSE @]
  /\ UNCHANGED <<ctlVars, vcpuVars, waiterVars, reqVars, lendVars, ws, work, bell, memVars>>

\* A Worker is gone. If it was not told to exit, it panicked, and its device is lost, even if
\* vmm-main has the Core. Its projections went with it.
RecvWorkerExited(m) ==
  /\ Live
  /\ HeadRep(m, "Exited")
  /\ PopRep(m)
  /\ ExecutorExited(m)
  /\ held' = [held EXCEPT ![m] = "Lost"]
  /\ returning' = [returning EXCEPT ![m] = FALSE]
  /\ dev' = [dev EXCEPT ![m] = CASE @ = "On" -> "Failed" [] @ = "Resetting" -> "Off" [] OTHER -> @]
  /\ revoking' = IF DeadWorkerRevokes THEN [i \in Retires |-> revoking[i] \ {m}] ELSE revoking
  /\ UNCHANGED <<epoch, target, kickPending, parkedSeen, facts, vcpuVars, waiterVars, reqVars,
                 cmd, ws, work, bell, retire>>

\* A Worker asks to take memory away (virtio-mem unplug): publish the new view and have every
\* Worker revoke its projection. Allowed while Pausing (LC 5.3), dropped while Stopping.
RecvRetire(m) ==
  /\ Live
  /\ HeadRep(m, "Retire")
  /\ PopRep(m)
  /\ LET i == Head(rep[m]).i
         alive == Workers \ exitedSeen
     IN IF vm = "Stopping"
          THEN /\ retire' = [retire EXCEPT ![i] = "Done"]
               /\ UNCHANGED <<revoking, cmd>>
          ELSE /\ retire' = [retire EXCEPT ![i] = "Waiting"]
               /\ revoking' = [revoking EXCEPT ![i] = alive]
               /\ cmd' = [n \in Workers |-> IF n \in alive THEN Append(cmd[n], RevokeCmd(i))
                                                            ELSE cmd[n]]
  /\ UNCHANGED <<ctlVars, vcpuVars, waiterVars, reqVars, dev, held, returning, ws, work, bell>>

RecvRevoked(m) ==
  /\ Live
  /\ HeadRep(m, "Revoked")
  /\ PopRep(m)
  /\ revoking' = [revoking EXCEPT ![Head(rep[m]).i] = @ \ {m}]
  /\ UNCHANGED <<ctlVars, vcpuVars, waiterVars, reqVars, dev, lendVars, ws, work, bell, retire>>

\* The grace period and then the leases are over, which takes every Worker not to be Busy.
\* Q5Retire.tla has the details; here the barrier is one step.
RetireClear(i) ==
  /\ Live /\ vm # "Stopping"
  /\ retire[i] = "Waiting"
  /\ \A m \in Workers : ws[m] # "Busy"
  /\ retire' = [retire EXCEPT ![i] = "Clear"]
  /\ UNCHANGED <<ctlVars, vcpuVars, waiterVars, reqVars, dev, lendVars, threadVars, revoking>>

\* Every projection is revoked as well: discard the memory.
RetireDone(i) ==
  /\ Live /\ vm # "Stopping"
  /\ retire[i] = "Clear" /\ revoking[i] = {}
  /\ retire' = [retire EXCEPT ![i] = "Done"]
  /\ UNCHANGED <<ctlVars, vcpuVars, waiterVars, reqVars, dev, lendVars, threadVars, revoking>>

(* ---------------- Worker thread ---------------- *)

workerFrame == <<ctlVars, vcpuVars, waiterVars, reqVars, dev, held, returning, memVars>>

\* Commands come before requests, so they wait for at most one request.
WorkerCommand(m) ==
  /\ Live
  /\ ws[m] \in {"Idle", "Active", "Failed"}
  /\ cmd[m] # <<>>
  /\ LET c == Head(cmd[m]) IN
       /\ (c.t = "Revoke" /\ ws[m] = "Idle") => IdleAnswersRevoke
       /\ cmd' = [cmd EXCEPT ![m] = Tail(@)]
       /\ CASE c.t = "Activate" ->
                 /\ ws' = [ws EXCEPT ![m] = IF ScanOnActivate THEN "Active" ELSE "Asleep"]
                 /\ UNCHANGED rep
            [] c.t = "Return" ->
                 /\ ws' = [ws EXCEPT ![m] = "Idle"]
                 /\ Report(m, Rep("Core"))
            [] c.t = "Revoke" ->
                 /\ Report(m, RetireRep("Revoked", c.i))
                 /\ UNCHANGED ws
            [] c.t \in {"Exit", "ExitWith"} ->
                 \* Flush the backend, if the Worker has it.
                 /\ ws' = [ws EXCEPT ![m] = IF ws[m] # "Idle" \/ c.t = "ExitWith"
                                               THEN "Flushed" ELSE "Bare"]
                 /\ Report(m, Rep("Exited"))
  /\ UNCHANGED <<work, bell, workerFrame>>

\* Take the next request, or go to sleep if there is none. Looking at the queue once more after
\* asking for notifications (EVENT_IDX) is part of this step.
WorkerServe(m) ==
  /\ Live
  /\ ws[m] = "Active" /\ cmd[m] = <<>>
  /\ ws' = [ws EXCEPT ![m] = IF work[m] THEN "Busy" ELSE "Asleep"]
  /\ work' = [work EXCEPT ![m] = FALSE]
  /\ UNCHANGED <<cmd, rep, bell, workerFrame>>

\* The request is complete: written pages are marked dirty, leases released, the used ring
\* written and the interrupt sent.
WorkerDone(m) ==
  /\ Live
  /\ ws[m] = "Busy"
  /\ ws' = [ws EXCEPT ![m] = "Active"]
  /\ UNCHANGED <<cmd, rep, work, bell, workerFrame>>

\* poll() returns, and both eventfds are read before anything else happens.
WorkerWake(m) ==
  /\ Live
  /\ ws[m] = "Asleep" /\ (bell[m] \/ cmd[m] # <<>>)
  /\ ws' = [ws EXCEPT ![m] = "Active"]
  /\ bell' = [bell EXCEPT ![m] = FALSE]
  /\ UNCHANGED <<cmd, rep, work, workerFrame>>

\* Not fair: a broken driver, a bug, and a request to take memory away.
WorkerFail(m) ==
  /\ Live
  /\ ws[m] = "Busy"
  /\ ws' = [ws EXCEPT ![m] = "Failed"]
  /\ Report(m, Rep("Failed"))
  /\ UNCHANGED <<cmd, work, bell, workerFrame>>

WorkerPanic(m) ==
  /\ Live
  /\ ws[m] \in {"Idle", "Active", "Busy", "Asleep", "Failed"}
  /\ ws' = [ws EXCEPT ![m] = "Panicked"]
  /\ Report(m, Rep("Exited"))
  /\ UNCHANGED <<cmd, work, bell, workerFrame>>

WorkerRetire(m, i) ==
  /\ Live
  /\ ws[m] = "Busy" /\ retire[i] = "Unused"
  /\ retire' = [retire EXCEPT ![i] = "Asked"]
  /\ Report(m, RetireRep("Retire", i))
  /\ UNCHANGED <<ctlVars, vcpuVars, waiterVars, reqVars, dev, lendVars, ws, work, bell, revoking>>

(* ---------------- vmm-main: decisions and timers ---------------- *)

\* Stage 2 (time anchor + PIT stop) is synchronous and atomic; mints AllParked.
Stage2 ==
  /\ vm = "Pausing"
  /\ Stage1Complete
  /\ vm' = "Paused"
  /\ ReplyWaiting("Ok")
  /\ UNCHANGED <<epoch, target, kickPending, parkedSeen, exitedSeen, facts, exitKind, unmapped,
                 vcpuVars, reqVars, ioVars>>

\* One waiter's deadline expires. Only that waiter is answered (C11).
WaiterTimeout(w) ==
  /\ vm = "Pausing"
  /\ wStatus[w] = "Waiting"
  /\ CASE TimeoutPolicy = "Report" ->
            /\ wStatus' = [wStatus EXCEPT ![w] = "Done"]
            /\ wReplies' = [wReplies EXCEPT ![w] = @ + 1]
            /\ UNCHANGED <<ctlVars, lendVars>>
       [] TimeoutPolicy = "Resume" ->
            \* Negative c: the timeout cancels the pause.
            /\ ReplyWaiting("Aborted")   \* w itself gets PauseTimedOut
            /\ ResumeAll
            /\ UNCHANGED <<epoch, kickPending, exitedSeen, facts, exitKind, unmapped>>
       [] TimeoutPolicy = "Stop" ->
            \* Negative c: the timeout escalates to a whole-VM fault.
            /\ ReplyWaiting("Interrupted")   \* w itself gets PauseTimedOut
            /\ vm' = "Stopping"
            /\ target' = [v \in Vcpus |-> ExitT]
            /\ kickPending' = [v \in Vcpus |-> kickPending[v] \/ vs[v] # "Exited"]
            /\ parkedSeen' = {}
            /\ facts' = facts \cup {"PauseTimeout"}
            /\ ExitAll
            /\ UNCHANGED <<epoch, exitedSeen, exitKind, unmapped>>
  /\ UNCHANGED <<vcpuVars, reqVars, dev, threadVars, memVars>>

\* The stopping deadline expires before AllExited: record the fault, never munmap.
StoppingTimeout ==
  /\ vm = "Stopping"
  /\ vm' = "Exited"
  /\ exitKind' = "TimedOut"
  /\ facts' = facts \cup {"StoppingTimeout"}
  /\ UNCHANGED <<epoch, target, kickPending, parkedSeen, exitedSeen, unmapped,
                 vcpuVars, waiterVars, reqVars, ioVars>>

\* Legitimate rest: the process has exited, or the VM stays Paused.
Rest == vm \in {"Paused", "Exited"} /\ UNCHANGED vars

(* ---------------- Specification ---------------- *)

Environment ==
  \/ \E w \in Waiters : ReqPause(w)
  \/ ReqResume \/ ReqPowerOff \/ ReqShutdownVmm \/ HostSignal

\* Choices of the guest, and faults.
GuestNext ==
  \/ \E v \in Vcpus :
       \/ GuestSlowExit(v) \/ GuestExit(v)
       \/ \E m \in Workers : GuestNotify(v, m)
  \/ \E m \in Workers :
       \/ WorkerFail(m) \/ WorkerPanic(m)
       \/ \E i \in Retires : WorkerRetire(m, i)

WorkerNext(m) == WorkerCommand(m) \/ WorkerServe(m) \/ WorkerDone(m) \/ WorkerWake(m)
RecvReport(m) ==
  RecvCore(m) \/ RecvFailed(m) \/ RecvWorkerExited(m) \/ RecvRetire(m) \/ RecvRevoked(m)

\* Steps of the protocol itself (threads, vmm-main, waiter timers): no request, no guest
\* choice, and not the stopping timer, which could always end Stopping.
ProtocolNext ==
  \/ \E v \in Vcpus :
       \/ DeliverKick(v) \/ Interrupt(v) \/ Reenter(v) \/ ReadTarget(v) \/ Wake(v) \/ HeldExit(v)
       \/ ServeSlow(v) \/ RecvParked(v) \/ RecvStop(v) \/ RecvExited(v)
  \/ \E m \in Workers : WorkerNext(m) \/ RecvReport(m)
  \/ \E i \in Retires : RetireClear(i) \/ RetireDone(i)
  \/ Stage2
  \/ \E w \in Waiters : WaiterTimeout(w)

Next == Environment \/ GuestNext \/ ProtocolNext \/ StoppingTimeout \/ Rest

\* Threads, vmm-main and timers are weakly fair; the guest and the environment are not.
\* A Worker has at most one of its steps enabled at a time (other than faults).
\* RetireClear is strongly fair: a grace period only waits for what was there when it started,
\* which this spec does not track, so a Worker that is Busy again and again must not delay it.
Fairness ==
  /\ \A v \in Vcpus :
       /\ WF_vars(DeliverKick(v)) /\ WF_vars(Interrupt(v)) /\ WF_vars(Reenter(v))
       /\ WF_vars(ReadTarget(v)) /\ WF_vars(Wake(v)) /\ WF_vars(HeldExit(v))
       /\ WF_vars(ServeSlow(v)) /\ WF_vars(RecvParked(v)) /\ WF_vars(RecvStop(v))
       /\ WF_vars(RecvExited(v))
  /\ \A m \in Workers : WF_vars(RecvReport(m)) /\ (FairWorkers => WF_vars(WorkerNext(m)))
  /\ \A i \in Retires : SF_vars(RetireClear(i)) /\ WF_vars(RetireDone(i))
  /\ WF_vars(Stage2)
  /\ \A w \in Waiters : WF_vars(WaiterTimeout(w))
  /\ IF FairStoppingTimeout THEN WF_vars(StoppingTimeout) ELSE TRUE

Spec == Init /\ [][Next]_vars /\ Fairness

(* ---------------- Safety properties (names follow LC section 6) ---------------- *)

\* C1: the protocol never gets stuck. Outside legitimate rest (Paused, Exited, or a running
\* guest with nothing pending) some protocol step is enabled without help from the
\* environment or the guest; in particular Pausing and Stopping always make progress, and so
\* do resets and retires.
C1_NoStuck ==
  \/ vm \in {"Paused", "Exited"}
  \/ /\ vm = "Running" /\ \A v \in Vcpus : vs[v] = "InGuest"
     /\ \A m \in Workers : dev[m] # "Resetting" /\ ~returning[m]
     /\ \A i \in Retires : ~InFlight(i)
  \/ ENABLED ProtocolNext

\* C2: RunTarget::Exit is absorbing.
C2_ExitAbsorbing == [][\A v \in Vcpus : target[v] = ExitT => target'[v] = ExitT]_vars

\* C3 (safety part): RunTarget is only read, and a vCPU only parks or exits, after every
\* fragment of the current instruction completed.
C3_ConvergedAtEintr ==
  \A v \in Vcpus : vs[v] \in {"Interrupted", "Parked", "Exited"} => frags[v] = 0

\* C4: entering and staying in Paused, every vCPU is parked in the current epoch with no
\* in-flight KVM_RUN, userspace I/O completion or slow exit; every Worker is idle, with nothing
\* in its channels, or dead (vmm-main may not know yet); and no retire is in flight.
C4_AllParked ==
  vm = "Paused" =>
    \A v \in Vcpus :
      /\ vs[v] = "Parked" /\ parkedAt[v] = epoch /\ target[v] = ParkT(epoch)
      /\ frags[v] = 0 /\ ~slowReplied[v]
      /\ \A i \in 1..Len(chan[v]) : chan[v][i].t # "Slow"
C4_AllReturned ==
  vm = "Paused" =>
    /\ \A m \in Workers :
         /\ ws[m] \in {"Idle", "Panicked"}
         /\ held[m] # "None"
         /\ IF ws[m] = "Idle" THEN cmd[m] = <<>> /\ rep[m] = <<>>
                             ELSE \A i \in 1..Len(rep[m]) : rep[m][i].t = "Exited"
    /\ \A i \in Retires : retire[i] \in {"Unused", "Done"}

\* C5: once every Core is back, a pause has no new retires to wait for.
RetiresInFlight == {i \in Retires : InFlight(i)}
C5_NoNewRetire ==
  [][(vm = "Pausing" /\ vm' = "Pausing" /\ AllCoresHome) =>
       RetiresInFlight' \subseteq RetiresInFlight]_vars

\* C7: preemption is monotone; once Stopping, every target is Exit, facts only grow,
\* and a parked vCPU goes straight to Exited without running the guest again.
C7_StoppingTargets ==
  vm \in {"Stopping", "Exited"} =>
    /\ facts # {} /\ \A v \in Vcpus : target[v] = ExitT
    /\ \A m \in Workers :
         \/ ws[m] \in {"Flushed", "Bare", "Panicked"} \/ returning[m]
         \/ \E i \in 1..Len(cmd[m]) : cmd[m][i].t \in {"Exit", "ExitWith"}

C7_Monotone ==
  [][/\ vm \in {"Stopping", "Exited"} => vm' \in {"Stopping", "Exited"}
     /\ vm = "Exited" => vm' = "Exited"
     /\ facts \subseteq facts'
     /\ \A v \in Vcpus : (vm' = "Stopping" /\ vs[v] = "Parked") => vs'[v] \in {"Parked", "Exited"}
    ]_vars

\* C8: HostMemory is unmapped only behind AllExited; never after StoppingTimeout.
C8_UnmapGated ==
  /\ unmapped => (exitKind = "AllExited" /\ exitedSeen = Vcpus \cup Workers
                  /\ \A v \in Vcpus : vs[v] = "Exited"
                  /\ \A m \in Workers : ws[m] \in {"Flushed", "Bare", "Panicked"})
  /\ exitKind = "TimedOut" => ~unmapped
  /\ (vm = "Exited" /\ exitKind = "AllExited") => unmapped

\* C9: every request and every Pause waiter is answered exactly once; waiters exist only
\* in Pausing.
C9_ReplyOnce ==
  /\ \A w \in Waiters :
       /\ wReplies[w] = (IF wStatus[w] = "Done" THEN 1 ELSE 0)
       /\ wStatus[w] = "Waiting" => vm = "Pausing"
  /\ \A k \in ReqKinds \ {"Signal"} : replied[k] = sent[k]

\* C10: while Pausing, a Core that is back stays back, and none is lent on arrival either.
Lending(m) == \E i \in 1..Len(cmd[m]) : cmd[m][i].t = "Activate"
C10_CoresStay ==
  [][(vm = "Pausing" /\ vm' = "Pausing") =>
       \A m \in Workers : /\ held[m] # "None" => held'[m] # "None"
                          /\ Lending(m)' => Lending(m)]_vars

\* C11: a waiter timeout answers only that waiter; machine state and slots are unchanged.
\* Stated over the timeout step itself, since the reply kind is not a variable.
C11_TimeoutOnlyReplies ==
  [][\A w \in Waiters :
       WaiterTimeout(w) =>
         /\ UNCHANGED <<vm, epoch, target, kickPending, parkedSeen, facts, ioVars>>
         /\ \A u \in Waiters \ {w} : wStatus'[u] = wStatus[u]
    ]_vars

\* C13: a PowerOffVm rejected in Busy (Pausing) only replies.
C13_RejectedNoChange ==
  [][(sent'["PowerOff"] = sent["PowerOff"] + 1 /\ vm = "Pausing") =>
       UNCHANGED <<vm, epoch, target, kickPending, parkedSeen, facts, waiterVars, ioVars>>
    ]_vars

\* C14: in Running (including right after a Resume abort) every slot is Run, and vmm-main keeps
\* no Core of a device that works.
C14_RunningTargets ==
  vm = "Running" =>
    /\ \A v \in Vcpus : target[v] = RunT
    /\ \A m \in Workers : ~(held[m] = "Core" /\ dev[m] = "On")

\* C15: whenever every executor exits, every backend was flushed by its Worker, except those
\* whose Worker panicked. The flush itself may fail, which is only logged.
C15_Flushed ==
  exitKind = "AllExited" => \A m \in Workers : ws[m] \in {"Flushed", "Panicked"}

\* C16: a Worker does not sleep while there are requests that nothing will wake it for.
C16_NoLostRequest ==
  \A m \in Workers : (ws[m] = "Asleep" /\ work[m]) => (bell[m] \/ cmd[m] # <<>>)

\* C17: a Worker only reads commands that make sense to it, which the code relies on.
C17_CommandsFit ==
  \A m \in Workers : cmd[m] # <<>> =>
    /\ (ws[m] = "Idle") => Head(cmd[m]).t \notin {"Return", "Exit"}
    /\ (ws[m] \in {"Active", "Busy", "Asleep", "Failed"}) =>
         Head(cmd[m]).t \notin {"Activate", "ExitWith"}

(* ---------------- Liveness ---------------- *)

\* (a) Every Pause waiter is eventually answered (done, preempted, aborted or timed out).
La_WaiterAnswered == \A w \in Waiters : wStatus[w] = "Waiting" ~> wStatus[w] = "Done"

\* (b) Pausing ends: Paused, aborted to Running, or preempted to Stopping.
Lb_PausingEnds == vm = "Pausing" ~> vm \in {"Paused", "Running", "Stopping", "Exited"}

\* (c) After shutdown starts the process reaches its terminal state.
Lc_StoppingEnds == vm = "Stopping" ~> vm = "Exited"

\* (d) A reset ends, and so does a retire, unless the VM stops first.
Ld_ResetEnds == \A m \in Workers :
  dev[m] = "Resetting" ~> (dev[m] # "Resetting" \/ vm \in {"Stopping", "Exited"})
Le_RetireEnds == \A i \in Retires :
  (retire[i] = "Asked" \/ InFlight(i)) ~> (retire[i] = "Done" \/ vm \in {"Stopping", "Exited"})
=============================================================================
