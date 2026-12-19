--------------------------- MODULE QuiesceAndStop ---------------------------
(* Quiesce (Pausing -> Paused), Resume (including abort from Pausing) and      *)
(* Stopping convergence between vmm-main and N vCPU threads.                   *)
(*                                                                             *)
(* Step 1 of docs/drafts/lifecycle-concurrency.md section 7: vmm-main + vCPUs   *)
(* + Pause waiters. Workers, Core lending and memory retire are added in step  *)
(* 2; their hooks are Stage1Complete and the Stopping executor set.            *)
(* See docs/specs/lifecycle/README.md for variable/action mappings and results. *)
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS
  Vcpus,                \* vCPU thread identities
  Waiters,              \* identities of Pause requests (each is sent at most once)
  MaxFrags,             \* maximum userspace I/O fragments of one instruction
  MaxResumes,           \* bound on Resume requests sent by the environment
  \* Variant switches. All TRUE / "Report" is the protocol of LC section 4.
  ConvergeLoop,         \* FALSE: one re-entry after a kick, then read RunTarget (negative a)
  ServeSlowInPausing,   \* FALSE: vmm-main stops serving slow exits while Pausing (negative a)
  CheckEpoch,           \* FALSE: vmm-main counts Parked reports of any epoch
  TimeoutPolicy,        \* "Report" | "Resume" | "Stop": Pausing waiter timeout (negative c)
  AbortRepliesWaiters,  \* FALSE: Resume abort drops the remaining waiters (negative e)
  RejectPowerOffInBusy, \* FALSE: PowerOffVm is accepted while Pausing (negative f)
  FairStoppingTimeout   \* FALSE: the stopping timer may never fire (liveness without it)

ASSUME MaxFrags \in Nat \ {0} /\ MaxResumes \in Nat
ASSUME TimeoutPolicy \in {"Report", "Resume", "Stop"}
ASSUME {ConvergeLoop, ServeSlowInPausing, CheckEpoch, AbortRepliesWaiters,
        RejectPowerOffInBusy, FairStoppingTimeout} \subseteq BOOLEAN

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
  \* requests and replies (C9)
  wStatus,      \* Pause request w: "Unsent" | "Waiting" | "Done"
  wReplies,     \* number of replies sent through w's ReplyToken
  sent,         \* requests of other kinds the environment has sent
  replied       \* replies vmm-main has sent to them

ctlVars == <<vm, epoch, target, kickPending, parkedSeen, exitedSeen, facts, exitKind, unmapped>>
vcpuVars == <<vs, ie, frags, parkedAt, slowReplied, chan>>
waiterVars == <<wStatus, wReplies>>
reqVars == <<sent, replied>>
vars == <<ctlVars, vcpuVars, waiterVars, reqVars>>

ReqKinds == {"Resume", "PowerOff", "Shutdown", "Signal"}
Budget == [k \in ReqKinds |-> IF k = "Resume" THEN MaxResumes ELSE 1]

TypeOK ==
  /\ vm \in {"Running", "Pausing", "Paused", "Stopping", "Exited"}
  /\ epoch \in 0..MaxEpoch
  /\ target \in [Vcpus -> Targets]
  /\ kickPending \in [Vcpus -> BOOLEAN]
  /\ parkedSeen \subseteq Vcpus /\ exitedSeen \subseteq Vcpus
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

\* The spec starts after a synchronous build: the machine runs, every vCPU is in KVM_RUN.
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

Live == vm # "Exited"   \* once vmm-main exits, the process (and every thread) is gone

Send(v, m) == chan' = [chan EXCEPT ![v] = Append(@, m)]
Pop(v) == chan' = [chan EXCEPT ![v] = Tail(@)]

(* ---------------- vmm-main helpers ---------------- *)

\* Reply to every remaining waiter, each exactly once. The reply kind (Ok, PauseTimedOut,
\* PauseAborted, InterruptedByShutdown, rejected) is not a variable: no step reads it.
ReplyWaiting(kind) ==
  /\ wStatus' = [w \in Waiters |-> IF wStatus[w] = "Waiting" THEN "Done" ELSE wStatus[w]]
  /\ wReplies' = [w \in Waiters |-> IF wStatus[w] = "Waiting" THEN wReplies[w] + 1 ELSE wReplies[w]]

\* Merge an exit cause; from Running/Pausing/Paused preempt into Stopping (LC 4.3):
\* every RunTarget becomes Exit (parked vCPUs are never resumed first), live vCPUs are
\* kicked, and every remaining waiter is answered InterruptedByShutdown.
\* Step 2 adds: Workers get Exit, no new retire starts.
StopWith(cause) ==
  /\ facts' = facts \cup {cause}
  /\ IF vm \in {"Running", "Pausing", "Paused"}
       THEN /\ vm' = "Stopping"
            /\ target' = [v \in Vcpus |-> ExitT]
            /\ kickPending' = [v \in Vcpus |-> kickPending[v] \/ vs[v] # "Exited"]
            /\ parkedSeen' = {}
            /\ ReplyWaiting("Interrupted")
       ELSE UNCHANGED <<vm, target, kickPending, parkedSeen, waiterVars>>

\* Stage 1 completion. Step 2 adds: /\ every Worker returned its Core /\ retires = {}.
Stage1Complete == parkedSeen = Vcpus

\* Write Park(epoch + 1) to every slot, then kick every vCPU.
StartPausing ==
  /\ vm' = "Pausing"
  /\ epoch' = epoch + 1
  /\ target' = [v \in Vcpus |-> ParkT(epoch + 1)]
  /\ kickPending' = [v \in Vcpus |-> vs[v] # "Exited"]
  /\ parkedSeen' = {}

\* Resume from Paused, or abort from Pausing: every slot becomes Run. Parked vCPUs are woken
\* through the slot's condvar; vCPUs still converging read Run at their next EINTR.
ResumeAll ==
  /\ vm' = "Running"
  /\ target' = [v \in Vcpus |-> RunT]
  /\ parkedSeen' = {}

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
            /\ UNCHANGED <<wReplies, ctlVars>>
       [] vm \in {"Paused", "Stopping"} ->
            \* Answered at once: Ok when already Paused, rejected while Stopping.
            /\ wStatus' = [wStatus EXCEPT ![w] = "Done"]
            /\ wReplies' = [wReplies EXCEPT ![w] = @ + 1]
            /\ UNCHANGED ctlVars
  /\ UNCHANGED <<vcpuVars, reqVars>>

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
            UNCHANGED <<ctlVars, waiterVars>>
  /\ UNCHANGED vcpuVars

ReqPowerOff ==
  /\ Live
  /\ SendReq("PowerOff")
  /\ Reply("PowerOff")
  /\ IF vm \in {"Running", "Paused"} \/ (vm = "Pausing" /\ ~RejectPowerOffInBusy)
       THEN StopWith("PowerOff")
       ELSE \* Admission: Err(Busy) in Pausing, not-now in Stopping; nothing changes.
            UNCHANGED <<vm, target, kickPending, parkedSeen, facts, waiterVars>>
  /\ UNCHANGED <<epoch, exitedSeen, exitKind, unmapped, vcpuVars>>

\* ShutdownVmm request and host signal preempt from any live state (no admission).
ReqShutdownVmm ==
  /\ Live
  /\ SendReq("Shutdown")
  /\ Reply("Shutdown")
  /\ StopWith("ShutdownVmm")
  /\ UNCHANGED <<epoch, exitedSeen, exitKind, unmapped, vcpuVars>>

HostSignal ==
  /\ Live
  /\ SendReq("Signal")
  /\ StopWith("Signal")
  /\ UNCHANGED <<replied, epoch, exitedSeen, exitKind, unmapped, vcpuVars>>

(* ---------------- Guest behavior (not fair) ---------------- *)

\* The guest executes an instruction that exits to userspace in k fragments
\* (cross-page MMIO: k = 2). The first fragment is forwarded as a slow exit.
GuestSlowExit(v) ==
  /\ Live
  /\ vs[v] = "InGuest" /\ ie[v] = 0
  /\ \E k \in 1..MaxFrags : frags' = [frags EXCEPT ![v] = k - 1]
  /\ vs' = [vs EXCEPT ![v] = "SlowPending"]
  /\ Send(v, Msg("Slow", 0))
  /\ UNCHANGED <<ie, parkedAt, slowReplied, ctlVars, waiterVars, reqVars>>

\* Triple fault, ACPI S5, reset (RebootPolicy::Exit), crash, internal error: reported as a
\* fact; the vCPU then waits for RunTarget::Exit (vcpu/thread.rs wait_for_exit).
GuestExit(v) ==
  /\ Live
  /\ vs[v] = "InGuest" /\ ie[v] = 0
  /\ vs' = [vs EXCEPT ![v] = "Held"]
  /\ Send(v, Msg("Stop", 0))
  /\ UNCHANGED <<ie, frags, parkedAt, slowReplied, ctlVars, waiterVars, reqVars>>

(* ---------------- vCPU thread (single convergence loop, LC 2.2) ---------------- *)

\* The kick signal handler sets immediate_exit = 1 whatever the thread is doing.
DeliverKick(v) ==
  /\ Live
  /\ kickPending[v]
  /\ kickPending' = [kickPending EXCEPT ![v] = FALSE]
  /\ ie' = IF vs[v] = "Exited" THEN ie ELSE [ie EXCEPT ![v] = 1]
  /\ UNCHANGED <<vm, epoch, target, parkedSeen, exitedSeen, facts, exitKind, unmapped,
                 vs, frags, parkedAt, slowReplied, chan, waiterVars, reqVars>>

\* KVM_RUN returns EINTR (kick in guest, or immediate_exit already set at entry);
\* KvmVcpu::run clears immediate_exit only here.
Interrupt(v) ==
  /\ Live
  /\ vs[v] = "InGuest" /\ ie[v] = 1
  /\ vs' = [vs EXCEPT ![v] = "Interrupted"]
  /\ ie' = [ie EXCEPT ![v] = 0]
  /\ UNCHANGED <<frags, parkedAt, slowReplied, chan, ctlVars, waiterVars, reqVars>>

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
  /\ UNCHANGED <<parkedAt, ctlVars, waiterVars, reqVars>>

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
  /\ UNCHANGED <<ie, frags, slowReplied, ctlVars, waiterVars, reqVars>>

\* A parked vCPU sleeps on the slot's condvar until RunTarget # Park(parkedAt).
Wake(v) ==
  /\ Live
  /\ vs[v] = "Parked"
  /\ target[v] # ParkT(parkedAt[v])
  /\ Dispatch(v)
  /\ UNCHANGED <<ie, frags, slowReplied, ctlVars, waiterVars, reqVars>>

\* After reporting a guest exit the vCPU only waits for Exit.
HeldExit(v) ==
  /\ Live
  /\ vs[v] = "Held"
  /\ target[v] = ExitT
  /\ vs' = [vs EXCEPT ![v] = "Exited"]
  /\ Send(v, Msg("Exited", 0))
  /\ UNCHANGED <<ie, frags, parkedAt, slowReplied, ctlVars, waiterVars, reqVars>>

(* ---------------- vmm-main: consume reports (one top-level select! step each) ---------------- *)

Head1(v, t) == chan[v] # <<>> /\ Head(chan[v]).t = t

\* Serve a slow exit and write the single-slot reply. The access itself may be a guest exit
\* (ACPI S5 or reset port); the stop is applied before replying (machine/run.rs on_report).
ServeSlow(v) ==
  /\ Live
  /\ Head1(v, "Slow")
  /\ ServeSlowInPausing \/ vm # "Pausing"
  /\ Pop(v)
  /\ slowReplied' = [slowReplied EXCEPT ![v] = TRUE]
  /\ \/ UNCHANGED <<vm, target, kickPending, parkedSeen, facts, waiterVars>>
     \/ StopWith("Guest")
  /\ UNCHANGED <<vs, ie, frags, parkedAt, epoch, exitedSeen, exitKind, unmapped, reqVars>>

\* Parked reports from another round are stale and ignored.
RecvParked(v) ==
  /\ Live
  /\ Head1(v, "Parked")
  /\ Pop(v)
  /\ parkedSeen' = IF vm = "Pausing" /\ (Head(chan[v]).e = epoch \/ ~CheckEpoch)
                     THEN parkedSeen \cup {v} ELSE parkedSeen
  /\ UNCHANGED <<vm, epoch, target, kickPending, exitedSeen, facts, exitKind, unmapped,
                 vs, ie, frags, parkedAt, slowReplied, waiterVars, reqVars>>

RecvStop(v) ==
  /\ Live
  /\ Head1(v, "Stop")
  /\ Pop(v)
  /\ StopWith("Guest")
  /\ UNCHANGED <<epoch, exitedSeen, exitKind, unmapped, vs, ie, frags, parkedAt, slowReplied, reqVars>>

\* The thread's drop guard sent Exited, so join() returns at once. The last one in Stopping
\* mints AllExited: drop devices and KvmVm, then munmap HostMemory, then exit.
\* Step 2 adds Workers to the executor set.
RecvExited(v) ==
  /\ Live
  /\ Head1(v, "Exited")
  /\ Pop(v)
  /\ exitedSeen' = exitedSeen \cup {v}
  /\ IF vm = "Stopping" /\ exitedSeen' = Vcpus
       THEN /\ vm' = "Exited"
            /\ exitKind' = "AllExited"
            /\ unmapped' = TRUE
       ELSE UNCHANGED <<vm, exitKind, unmapped>>
  /\ UNCHANGED <<epoch, target, kickPending, parkedSeen, facts,
                 vs, ie, frags, parkedAt, slowReplied, waiterVars, reqVars>>

(* ---------------- vmm-main: decisions and timers ---------------- *)

\* Stage 2 (time anchor + PIT stop) is synchronous and atomic; mints AllParked.
Stage2 ==
  /\ vm = "Pausing"
  /\ Stage1Complete
  /\ vm' = "Paused"
  /\ ReplyWaiting("Ok")
  /\ UNCHANGED <<epoch, target, kickPending, parkedSeen, exitedSeen, facts, exitKind, unmapped,
                 vcpuVars, reqVars>>

\* One waiter's deadline expires. Only that waiter is answered (C11).
WaiterTimeout(w) ==
  /\ vm = "Pausing"
  /\ wStatus[w] = "Waiting"
  /\ CASE TimeoutPolicy = "Report" ->
            /\ wStatus' = [wStatus EXCEPT ![w] = "Done"]
            /\ wReplies' = [wReplies EXCEPT ![w] = @ + 1]
            /\ UNCHANGED ctlVars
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
            /\ UNCHANGED <<epoch, exitedSeen, exitKind, unmapped>>
  /\ UNCHANGED <<vcpuVars, reqVars>>

\* The stopping deadline expires before AllExited: record the fault, never munmap.
StoppingTimeout ==
  /\ vm = "Stopping"
  /\ vm' = "Exited"
  /\ exitKind' = "TimedOut"
  /\ facts' = facts \cup {"StoppingTimeout"}
  /\ UNCHANGED <<epoch, target, kickPending, parkedSeen, exitedSeen, unmapped,
                 vcpuVars, waiterVars, reqVars>>

\* Legitimate rest: the process has exited, or the VM stays Paused.
Rest == vm \in {"Paused", "Exited"} /\ UNCHANGED vars

(* ---------------- Specification ---------------- *)

Environment ==
  \/ \E w \in Waiters : ReqPause(w)
  \/ ReqResume \/ ReqPowerOff \/ ReqShutdownVmm \/ HostSignal

GuestNext == \E v \in Vcpus : GuestSlowExit(v) \/ GuestExit(v)

\* Steps of the protocol itself (threads, vmm-main, timers): no request, no guest choice.
ProtocolNext ==
  \/ \E v \in Vcpus :
       \/ DeliverKick(v) \/ Interrupt(v) \/ Reenter(v) \/ ReadTarget(v) \/ Wake(v) \/ HeldExit(v)
       \/ ServeSlow(v) \/ RecvParked(v) \/ RecvStop(v) \/ RecvExited(v)
  \/ Stage2
  \/ \E w \in Waiters : WaiterTimeout(w)
  \/ StoppingTimeout

Next == Environment \/ GuestNext \/ ProtocolNext \/ Rest

\* Threads, vmm-main and timers are weakly fair; the guest and the environment are not.
Fairness ==
  /\ \A v \in Vcpus :
       /\ WF_vars(DeliverKick(v)) /\ WF_vars(Interrupt(v)) /\ WF_vars(Reenter(v))
       /\ WF_vars(ReadTarget(v)) /\ WF_vars(Wake(v)) /\ WF_vars(HeldExit(v))
       /\ WF_vars(ServeSlow(v)) /\ WF_vars(RecvParked(v)) /\ WF_vars(RecvStop(v))
       /\ WF_vars(RecvExited(v))
  /\ WF_vars(Stage2)
  /\ \A w \in Waiters : WF_vars(WaiterTimeout(w))
  /\ IF FairStoppingTimeout THEN WF_vars(StoppingTimeout) ELSE TRUE

Spec == Init /\ [][Next]_vars /\ Fairness

(* ---------------- Safety properties (names follow LC section 6) ---------------- *)

\* C1: the protocol never gets stuck. Outside legitimate rest (Paused, Exited, or a running
\* guest with nothing pending) some protocol step is enabled without help from the
\* environment or the guest; in particular Pausing and Stopping always make progress.
C1_NoStuck ==
  \/ vm \in {"Paused", "Exited"}
  \/ (vm = "Running" /\ \A v \in Vcpus : vs[v] = "InGuest")
  \/ ENABLED ProtocolNext

\* C2: RunTarget::Exit is absorbing.
C2_ExitAbsorbing == [][\A v \in Vcpus : target[v] = ExitT => target'[v] = ExitT]_vars

\* C3 (safety part): RunTarget is only read, and a vCPU only parks or exits, after every
\* fragment of the current instruction completed.
C3_ConvergedAtEintr ==
  \A v \in Vcpus : vs[v] \in {"Interrupted", "Parked", "Exited"} => frags[v] = 0

\* C4 (vCPU part): entering and staying in Paused, every vCPU is parked in the current
\* epoch with no in-flight KVM_RUN, userspace I/O completion or slow exit.
\* Step 2 adds: every Worker Idle with its Core at vmm-main; retires = {}.
C4_AllParked ==
  vm = "Paused" =>
    \A v \in Vcpus :
      /\ vs[v] = "Parked" /\ parkedAt[v] = epoch /\ target[v] = ParkT(epoch)
      /\ frags[v] = 0 /\ ~slowReplied[v]
      /\ \A i \in 1..Len(chan[v]) : chan[v][i].t # "Slow"

\* C7: preemption is monotone; once Stopping, every target is Exit, facts only grow,
\* and a parked vCPU goes straight to Exited without running the guest again.
C7_StoppingTargets ==
  vm \in {"Stopping", "Exited"} => (facts # {} /\ \A v \in Vcpus : target[v] = ExitT)

C7_Monotone ==
  [][/\ vm \in {"Stopping", "Exited"} => vm' \in {"Stopping", "Exited"}
     /\ vm = "Exited" => vm' = "Exited"
     /\ facts \subseteq facts'
     /\ \A v \in Vcpus : (vm' = "Stopping" /\ vs[v] = "Parked") => vs'[v] \in {"Parked", "Exited"}
    ]_vars

\* C8: HostMemory is unmapped only behind AllExited; never after StoppingTimeout.
C8_UnmapGated ==
  /\ unmapped => (exitKind = "AllExited" /\ exitedSeen = Vcpus
                  /\ \A v \in Vcpus : vs[v] = "Exited")
  /\ exitKind = "TimedOut" => ~unmapped
  /\ (vm = "Exited" /\ exitKind = "AllExited") => unmapped

\* C9: every request and every Pause waiter is answered exactly once; waiters exist only
\* in Pausing.
C9_ReplyOnce ==
  /\ \A w \in Waiters :
       /\ wReplies[w] = (IF wStatus[w] = "Done" THEN 1 ELSE 0)
       /\ wStatus[w] = "Waiting" => vm = "Pausing"
  /\ \A k \in ReqKinds \ {"Signal"} : replied[k] = sent[k]

\* C11: a waiter timeout answers only that waiter; machine state and slots are unchanged.
\* Stated over the timeout step itself, since the reply kind is not a variable.
C11_TimeoutOnlyReplies ==
  [][\A w \in Waiters :
       WaiterTimeout(w) =>
         /\ UNCHANGED <<vm, epoch, target, kickPending, parkedSeen, facts>>
         /\ \A u \in Waiters \ {w} : wStatus'[u] = wStatus[u]
    ]_vars

\* C13: a PowerOffVm rejected in Busy (Pausing) only replies.
C13_RejectedNoChange ==
  [][(sent'["PowerOff"] = sent["PowerOff"] + 1 /\ vm = "Pausing") =>
       UNCHANGED <<vm, epoch, target, kickPending, parkedSeen, facts, waiterVars>>
    ]_vars

\* C14: in Running (including right after a Resume abort) every slot is Run.
\* Step 2 adds: every parked Worker's Core lent out again, draining Workers target Active.
C14_RunningTargets == vm = "Running" => \A v \in Vcpus : target[v] = RunT

(* ---------------- Liveness ---------------- *)

\* (a) Every Pause waiter is eventually answered (done, preempted, aborted or timed out).
La_WaiterAnswered == \A w \in Waiters : wStatus[w] = "Waiting" ~> wStatus[w] = "Done"

\* (b) Pausing ends: Paused, aborted to Running, or preempted to Stopping.
Lb_PausingEnds == vm = "Pausing" ~> vm \in {"Paused", "Running", "Stopping", "Exited"}

\* (c) After shutdown starts the process reaches its terminal state.
Lc_StoppingEnds == vm = "Stopping" ~> vm = "Exited"
=============================================================================
