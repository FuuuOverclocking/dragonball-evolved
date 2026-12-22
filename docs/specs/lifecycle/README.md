# 静止与停机 (`QuiesceAndStop`) TLA+ 规约与 TLC 检查记录

> 规约文件: `docs/specs/lifecycle/QuiesceAndStop.tla`. 依据: `docs/drafts/lifecycle-concurrency.md` (下称 LC) §2、§4、§6、§7. 当前为第 1 步: `vmm-main` + `N` 个 vCPU + `Pause` 等待者. Worker、`Core` 借还与内存 retire 留给第 2 步, 在 virtio 之后做 (§7).

## 1. 范围

- **包含**: vCPU 单循环收敛 (多段慢路径、`immediate_exit`、只在 `EINTR` 读 `RunTarget`、`Parked(epoch)` 回执), `Pausing` 两阶段静止 (Stage 2 为一个原子动作), 多等待者各自超时, `Resume` (从 `Paused` 恢复, 以及从 `Pausing` 显式中止), `PowerOffVm` 准入 (在 `Pausing` 中拒绝), `ShutdownVmm` / 宿主信号 / guest 退出抢占合流进入 `Stopping`, `Stopping` 收敛 (`AllExited` 门控 munmap, `StoppingTimeout` 跳过 munmap).
- **不包含**: 建机 (同步完成, 规约从 `Running` 开始, 见 `docs/lifecycle.md` §2.2); Worker、`Core`、retire/QSBR (C5、C6、C10、C12 与 LC §7.2 负例 b、d); `error_hold` / `ErrorHeld`; `Busy(Resuming)` (见疑点 3); Handover.

## 2. 模型与实现的对应关系

除 Stage 2 的时间锚点与 PIT 停表外, 第 1 步规约的动作都已有对应代码 (2026-12-21).

规约证明的是协议, 不是代码. `lifecycle/exhaustive_tests.rs` 用真实的决策层代码配上与本规约相同的 vCPU 模型 (不含分段 I/O 与信号投递), 跑遍 2 个 vCPU 与有限次请求的全部顺序, 逐步检查 C2、C4、C7、C8、C13、C14, 以及 C9 中 "每个请求要么立即答复一次, 要么开始等待进行中的暂停". C9 的其余部分 (等待者恰好被答复一次) 与 C11 归外壳的 `pause_waiters.rs`, 由它自己的测试检查.

### 变量映射

| TLA+ 变量 | 含义 | 对应代码 |
| :--- | :--- | :--- |
| `vm` | `"Running"` / `"Pausing"` / `"Paused"` / `"Stopping"` / `"Exited"` | `lifecycle/vmm.rs` `Vmm::{Running, Pausing, Paused, Stopping}`; `"Exited"` 即 `Next::Exit`, 之后 `vmm_main::run` 返回 `VmmExit` |
| `epoch` | 当前或上一轮 `park_epoch` | `lifecycle/running.rs` `Live::epoch` |
| `target` | 每核 `RunTarget` 槽 (`Run` / `Park(e)` / `Exit`) | `vcpu/run_target.rs` `RunTarget` |
| `kickPending` | 已调用 `VcpuKicker::kick()`, 信号尚未投递 | `kvm/kick.rs`; 由 `RunningMachine::set_target` 发出, vCPU 启动较晚时在处理 `Started` 时补发 |
| `parkedSeen` | 本轮已收到 `Parked(epoch)` 回执的 vCPU | `lifecycle/pausing.rs` `Pausing::pending` 的补集 |
| `exitedSeen` | 已收到 `Exited` 回执的 vCPU | `lifecycle/stopping.rs` `Stopping::pending` 的补集 |
| `facts` | `ExitFacts` (退出原因集合) | `lifecycle/facts.rs` `ExitFacts` |
| `exitKind` | `Stopping` 如何结束 | `Effect::Teardown(Some(AllExited))` 或 `Effect::Teardown(None)` |
| `unmapped` | `HostMemory` 已 munmap | `machine/run.rs` `release_host_memory` (只接受 `AllExited` 证明) |
| `vs` | vCPU 线程局部状态 `InGuest` / `SlowPending` / `Interrupted` / `Parked` / `Held` / `Exited` | `vcpu/thread.rs` `run_vcpu_thread` 的循环位置; `Held` 为上报 guest 退出后的 `wait_for_exit`; `Parked` 为 `follow_target` 中的 `wait_for_change` |
| `ie` | `kvm_run.immediate_exit` | `kvm/vcpu.rs` `KvmVcpu::run` (只在 `EINTR` 清零) |
| `frags` | 当前指令在本段之后还剩的用户态 I/O 分段 | 内核侧状态 (`KVM_MAX_MMIO_FRAGMENTS == 2`, LC §2.3 探针) |
| `parkedAt` | vCPU 停靠时读到的 `Park(e)` 中的 `e` | `vcpu/thread.rs` `follow_target` 的 `current` |
| `slowReplied` | 在途慢路径的单槽应答已写入 | `vcpu/mod.rs` `SlowExit::reply` (oneshot) |
| `chan` | 每个 vCPU 发往 `vmm-main` 的回执 FIFO | `VcpuReport` 的 mpsc 通道 (`SlowExit` / `Parked` / `Stop` / `Exited`) |
| `wStatus`, `wReplies` | 每个 `Pause` 请求 (等待者) 的状态与回复次数. 回复种类 (`Ok`、`PauseTimedOut`、`PauseAborted`、`InterruptedByShutdown`) 不建变量, 因为没有任何步骤读它, 建了会让状态数增加约 5 倍 (9.0M 对 1.7M) | `pause_waiters.rs` `PauseWaiters`; 后三种回复即 `ApiErrorKind::{TimedOut, Aborted, ShuttingDown}` |
| `sent`, `replied` | 其它请求 (`Resume` / `PowerOff` / `Shutdown`) 的发送与回复计数, 以及信号次数 | `lifecycle/vmm.rs` `Vmm::on_request` 产生的 `Effect::Reply` / `Effect::Reject` |

### 动作映射

| TLA+ 动作 | 含义 | 对应代码 |
| :--- | :--- | :--- |
| `ReqPause(w)` | `Running` 发起 `Pausing` (先写 `Park(epoch+1)` 再 kick); `Pausing` 中挂为新等待者; `Paused` 中立即回 `Ok`; `Stopping` 中拒绝 | `lifecycle/vmm.rs` `Vmm::on_request` `PauseVm` -> `Running::pause`, 等待者经 `Effect::AwaitPause` 交给外壳 |
| `ReqResume` | `Paused` 恢复; `Pausing` 中显式中止并回复剩余等待者 `PauseAborted`; 其它状态只回复 | `lifecycle/vmm.rs` `Vmm::on_request` `ResumeVm` -> `Live::run`; 等待者由 `PauseWaiters::settle` 答复 |
| `ReqPowerOff` | `Running`/`Paused` 进入 `Stopping`; `Pausing` 中回 `Err(Busy)` 不改状态; `Stopping` 中拒绝 | `lifecycle/vmm.rs` `Vmm::on_request` `PowerOffVm` |
| `ReqShutdownVmm` | 任意状态抢占或合并 | `lifecycle/vmm.rs` `Vmm::on_request` `ShutdownVmm` -> `Vmm::stop` |
| `HostSignal` | 同上, 无回复 | `lifecycle/vmm.rs` `Vmm::on_input` `Input::Signals` |
| `GuestSlowExit(v)` | guest 执行一条分 `k` 段 (`1..MaxFrags`) 的 I/O 指令, 转发第 1 段 | `vcpu/thread.rs` `IoIn`/`IoOut`/`MmioRead`/`MmioWrite` 分支 `forward_slow_exit` |
| `GuestExit(v)` | triple fault、S5、复位、崩溃等上报为事实, 然后只等 `Exit` | `vcpu/thread.rs` `stop_cause` + `VcpuReport::Stop` + `wait_for_exit` |
| `DeliverKick(v)` | 信号处理函数置 `immediate_exit = 1` | `kvm/kick.rs` 信号处理函数 |
| `Interrupt(v)` | `KVM_RUN` 返回 `EINTR`, 清 `immediate_exit` | `kvm/vcpu.rs` `KvmVcpu::run` -> `VcpuExit::Interrupted` |
| `Reenter(v)` | 收到应答后重入 `KVM_RUN`: 剩余分段继续抛出 (不看 `immediate_exit`), 末段后 `immediate_exit = 1` 则 `EINTR`, 否则回到 guest | `vcpu/thread.rs` 慢路径分支的 `continue` -> `bound.run()` |
| `ReadTarget(v)` | 只在 `EINTR` 后读 `RunTarget`: `Run` 继续, `Park(e)` 上报 `Parked(e)` 并睡眠, `Exit` 退出并上报 `Exited` | `vcpu/thread.rs` `follow_target` |
| `Wake(v)` | 停靠的 vCPU 在 `RunTarget # Park(parkedAt)` 时醒来并按新目标处理 | `vcpu/run_target.rs` `RunTargetReader::wait_for_change`, 之后由 `follow_target` 的循环处理新目标 |
| `HeldExit(v)` | 上报 guest 退出的 vCPU 看到 `Exit` 后退出 | `vcpu/thread.rs` `wait_for_exit` + `ExitedGuard` |
| `ServeSlow(v)` | 服务慢路径并写应答; 访问本身可能是 guest 退出 (先停机再应答) | `machine/run.rs` `on_report` `SlowExit` (`dispatch::handle_slow_access`) -> `Effect::CompleteSlowExit` |
| `RecvParked(v)` | 只计入本轮 `epoch` 的 `Parked` 回执 | `machine/run.rs` `on_report` `Parked` -> `Pausing::parked` |
| `RecvStop(v)` | guest 退出事实: 抢占或合并 | `machine/run.rs` `on_report` `Stop` -> `MachineInput::Stop` -> `Vmm::stop` |
| `RecvExited(v)` | 回收线程; `Stopping` 中最后一个时签发 `AllExited`, munmap 后退出 | `machine/run.rs` `on_report` `Exited` -> `Stopping::exited` -> `Effect::Teardown` |
| `StopWith(cause)` (辅助) | 合并事实; 从 `Running`/`Pausing`/`Paused` 抢占: 全部槽写 `Exit`、kick、剩余等待者回 `InterruptedByShutdown` | `Live::stop` -> `Stopping::enter` (`Effect::ExitAll`), 等待者由 `PauseWaiters::settle` 答复, VMM 直接退出时由 `vmm_main::wind_down` 答复; 已在停机则 `Stopping::stop` |
| `Stage2` | Stage 1 完成后原子地采集时间锚点、PIT 停表, 进入 `Paused`, 剩余等待者回 `Ok` | `Pausing::parked` 收到最后一个回执时 (与 `RecvParked` 合成一步); 时间锚点与 PIT 停表未实现, 归时钟专题 |
| `WaiterTimeout(w)` | 某等待者到期: 只回复它 `PauseTimedOut` | `vmm_main::drive` 等到 `PauseWaiters::deadline` -> `Shell::observe` -> `PauseWaiters::settle`, 不经过决策层 |
| `StoppingTimeout` | 停机超时: 记 `StoppingTimeout`, 不 munmap, 退出 | `Input::Deadline` -> `Stopping::on_deadline` -> `Stopping::time_out` -> `Effect::Teardown(None)` |
| `Rest` | `Paused` 或已退出时的空转 (避免把合法静止报成死锁) | - |

### 性质映射

| TLA+ 性质 | LC 编号 | 形式 | 说明 |
| :--- | :--- | :--- | :--- |
| `C1_NoStuck` | C1 | 不变量 | 除合法静止 (`Paused`、已退出、guest 正常运行且无待处理事项) 外, 总有一个协议动作 (`ProtocolNext`: 线程、`vmm-main`、定时器, 不含环境请求与 guest 行为) 可执行. 见建模简化 6 |
| `C2_ExitAbsorbing` | C2 | 动作性质 | `target[v] = Exit` 后永不改变 |
| `C3_ConvergedAtEintr` | C3 (安全部分) | 不变量 | 读 `RunTarget`、停靠或退出时当前指令已无剩余分段 |
| `C4_AllParked` | C4 (vCPU 部分) | 不变量 | `Paused` 下全部 vCPU `Parked` 于当前 `epoch`, 无在途分段、应答或慢路径回执 |
| `C7_StoppingTargets` + `C7_Monotone` | C7 | 不变量 + 动作性质 | `Stopping` 后全部槽为 `Exit`、事实非空且只增; 不会离开 `Stopping`/`Exited`; 已停靠 vCPU 在 `Stopping` 中只会直接退出 |
| `C8_UnmapGated` | C8 | 不变量 | munmap 必有 `AllExited` 且全部 vCPU 已退出; `StoppingTimeout` 后绝不 munmap |
| `C9_ReplyOnce` | C9 (安全部分) | 不变量 | 每个等待者 `Done` 时恰好回复 1 次, 之前 0 次; 等待者只存在于 `Pausing`; 其它请求回复数等于发送数 |
| `C11_TimeoutOnlyReplies` | C11 | 动作性质 | 等待者超时的那一步不改变 `vm`、`epoch`、`target`、kick、`parkedSeen`、事实与其它等待者 |
| `C13_RejectedNoChange` | C13 | 动作性质 | `Pausing` 中处理 `PowerOffVm` 的那一步不改变状态、槽、事实与等待者 |
| `C14_RunningTargets` | C14 (vCPU 部分) | 不变量 | `Running` (含中止后) 全部槽为 `Run` |
| `La_WaiterAnswered` | C9 (活性部分), LC §7.2 (a) | 活性 | 每个等待者最终得到回复 |
| `Lb_PausingEnds` | LC §7.2 (b) | 活性 | `Pausing` 最终进入 `Paused`、中止回 `Running` 或被抢占进入 `Stopping` |
| `Lc_StoppingEnds` | C7 活性部分, LC §7.2 (c) | 活性 | `Stopping` 最终退出 |

公平性: 线程动作、`vmm-main` 的各消费动作、`Stage2`、各等待者定时器取弱公平 (`WF`); guest 行为 (`GuestSlowExit`、`GuestExit`) 与环境请求不公平; `StoppingTimeout` 由常量 `FairStoppingTimeout` 决定是否公平. `LivenessNoStopTimer.cfg` 去掉停机定时器的公平性, 用来证明 `Stopping` 仅靠 `AllExited` 也能结束 (vCPU 不会卡在等 `vmm-main`).

## 3. 建模简化

1. **环境有界**: `Waiters = {w1, w2}` 是全部 `Pause` 请求, 每个只能发送一次 (即 `MaxWaiters = 2`); 每轮 `Pausing` 由一个新的 `Pause` 发起, 故 `epoch <= 2`. `Resume` 至多 `MaxResumes = 2` 次, `PowerOffVm`、`ShutdownVmm`、宿主信号各至多 1 次. guest 行为不设上限 (guest 退出后该 vCPU 只会退出, 慢路径在 `Running` 中构成有限状态的环).
2. **请求到达与处理合成一步**: `vmm-main` 单线程逐个处理请求, 处理时刻的状态决定结果, 中间排队不影响性质. 进程退出后不再有请求 (代码中排队的请求回 `ShuttingDown`).
3. **回执通道按 vCPU 分开的 FIFO**: 实际是一个 MPSC 通道 (全序), 模型允许 `vmm-main` 以任意顺序取各 vCPU 的队头, 是实际行为的超集.
4. **Stage 2 原子**: 时间锚点与 PIT 停表是同步 ioctl, 建模为一步 (见疑点 1).
5. **`GuestExit` 合并多种原因**: triple fault、S5、复位 (`RebootPolicy::Exit`)、崩溃、`InternalError` 等都是同一个 `"Guest"` 事实; 慢路径访问本身导致的退出 (S5/复位端口) 在 `ServeSlow` 中非确定地出现. `ShutdownVmm` 与信号作为不同原因保留, 以覆盖合并.
6. **C1 用 `ENABLED` 表达, 而非只靠 TLC 死锁检查**: 环境预算没用完时总有环境动作可执行, TLC 的死锁检查看不到 "协议自身卡住、只能等外部干预" 的状态. `C1_NoStuck` 只看协议动作. 同时仍打开 `CHECK_DEADLOCK`, 并用 `Rest` 让 `Paused` 与已退出成为合法静止.
7. **线程级故障未建模**: vCPU 绑定失败、panic 提前退出 (代码中进入 `Stopping`) 不在本模型中; vCPU 卡在内核态由 `StoppingTimeout` 的非确定触发覆盖 (超时可在 `Stopping` 的任意时刻发生).
8. **kicker 在初始状态已注册**: 规约从 `Running` 开始, 全部 vCPU 的 `VcpuKicker` 已就绪 (见疑点 7).
9. **`Resume` 与中止不 kick**: 停靠的 vCPU 由槽的 condvar 唤醒; 仍在收敛的 vCPU 会在下一次 `EINTR` 读到 `Run`. 之前残留的 `immediate_exit = 1` 只会造成一次无害的多余 `EINTR` (LC §2.2 情况 C), 模型覆盖了这种情况.

## 4. 运行方法

需要 Java 11+ 与 `tla2tools.jar` (默认 `$HOME/.local/lib/tla2tools.jar`, 可用 `TLA2TOOLS` 覆盖). 可以只跑部分配置, 额外的 JVM 参数用 `TLC_JAVA_OPTS` 传入:

```bash
cd docs/specs/lifecycle
./run.sh                       # all configurations
./run.sh Safety.cfg NegNoEpoch.cfg
```

日志在 `out/<配置名>.log` (已由 `.gitignore` 忽略). `run.sh` 传 `-noGenerateSpecTE`, 不会在规约旁生成 `*_TTrace_*` 文件.

## 5. 检查结果

- **工具版本**: `TLC2 Version 2026.12.16.022133 (rev: 7c00e6c)` (tla2tools v1.8.0), OpenJDK `21.0.13.1`, Linux `7.0.0-44-generic` x86_64, 192 个 worker 线程.
- **规模**: `Vcpus = {v1, v2}`, `Waiters = {w1, w2}`, `MaxFrags = 2`, `MaxResumes = 2` (环境上限见 §3 第 1 条). 全部 11 个配置依次运行共约 4 分钟.

| 配置 | 改动的开关 | 预期 | 实际 | 不同状态数 | 耗时 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `Safety.cfg` | - (不变量 + 动作性质) | 通过 | 无错通过 | 1,674,402 (生成 7,129,656) | 8s |
| `Liveness.cfg` | - (不变量 + 活性 a/b/c) | 通过 | 无错通过 | 1,674,402 | 1min 13s |
| `LivenessNoStopTimer.cfg` | `FairStoppingTimeout = FALSE` (活性 c) | 通过 | 无错通过 | 1,674,402 | 1min 05s |
| `NegSingleReentry.cfg` | `ConvergeLoop = FALSE` (LC §7.2 负例 a) | 违反 C4 | 违反 `C4_AllParked` | 1,304,156 | 5s |
| `NegNoServeInPausing.cfg` | `ServeSlowInPausing = FALSE` (负例 a) | 死锁 (C1) | 违反 `C1_NoStuck` | 63,377 | 2s |
| `NegNoServeLiveness.cfg` | 同上, 只查活性 | 违反活性 (b) | 违反 `Lb_PausingEnds` | 1,653,234 | 1min 08s |
| `NegTimeoutResume.cfg` | `TimeoutPolicy = "Resume"` (负例 c) | 违反 C11 | 违反 `C11_TimeoutOnlyReplies` | 2,448 | 0s |
| `NegTimeoutStop.cfg` | `TimeoutPolicy = "Stop"` (负例 c) | 违反 C11 | 违反 `C11_TimeoutOnlyReplies` | 3,045 | 0s |
| `NegAbortDropsWaiters.cfg` | `AbortRepliesWaiters = FALSE` (负例 e) | 违反 C9 | 违反 `C9_ReplyOnce` | 547 | 0s |
| `NegPowerOffInBusy.cfg` | `RejectPowerOffInBusy = FALSE` (负例 f) | 违反 C13 | 违反 `C13_RejectedNoChange` | 979 | 0s |
| `NegNoEpoch.cfg` | `CheckEpoch = FALSE` (额外负例) | 违反 C4 | 违反 `C4_AllParked` | 1,074,773 | 5s |

负例找到反例就停, 多 worker 下每次运行的状态数和反例长度会略有不同. 通过的配置状态数固定. 负例 b、d 属于第 2 步 (Worker、retire).

### 证明力的边界

- C11、C13, 以及 C9 中非 `Pause` 请求的部分, 在正例中由动作的写法直接成立. 规约只是写明约定, 并能识别违反它的写法; 代码是否遵守, 由 §2 所述的测试检查.
- 用 TLC 的 `-coverage` 确认过 `Safety.cfg` 中每个协议动作都执行过, 不是因为动作走不到而通过 (2026-12-18).

### 反例摘要

1. **`NegSingleReentry` (13 步)**: `w1` 发起 `Pausing(1)`; `v1` 执行跨页 MMIO, 第 1 段转为慢路径; kick 到达 (`immediate_exit = 1`); `vmm-main` 应答第 1 段; `v1` 只重入一次, 把第 2 段当作已收敛, 读到 `Park(1)` 后停靠, 此时 `frags = 1` (指令做了一半); `v2` 正常停靠; Stage 1 满足, 进入 `Paused`. `C4_AllParked` 中的 `frags = 0` 不成立. (若把 `C3_ConvergedAtEintr` 也加进这个配置, 会在 `v1` 错误收敛的那一步就报错.)
2. **`NegNoServeInPausing` (7 步)**: `Pausing` 期间两个 vCPU 各有一个慢路径在等应答, `vmm-main` 不服务; 唯一的等待者超时后, 没有任何协议动作可执行, 只能等外部请求来解救. `NegNoServeLiveness` 用活性 (b) 得到同样的结论: `Pausing` 永远停在原地.
3. **`NegTimeoutResume` / `NegTimeoutStop` (3-5 步)**: 等待者超时的那一步把 `vm` 改成了 `Running` (或 `Stopping`), 违反 C11.
4. **`NegAbortDropsWaiters` (3 步)**: `Pause` 后立即 `Resume` 中止, `w1` 的 `ReplyToken` 被丢弃而没有回复 (`wReplies = 0`), 违反 C9.
5. **`NegPowerOffInBusy` (3 步)**: `Pausing` 中的 `PowerOffVm` 被接受并把状态改成 `Stopping`, 违反 C13.
6. **`NegNoEpoch` (13 步)**: 第 1 轮中 `v1` 已停靠并发出 `Parked(1)`, 但 `vmm-main` 处理它之前先收到 `Resume` 中止; 随后第 2 轮 `Pausing(2)` 开始, 旧的 `Parked(1)` 被算进第 2 轮; `v2` 停靠后 Stage 1 误判完成, 进入 `Paused` 时 `v1` 还没在第 2 轮停靠. 这说明 `park_epoch` 是必要的, 不只是方便诊断.

## 6. 疑点 (LC 中有歧义或需要补充的地方)

规约在每处都取最保守的读法, 并在此列出. 以下描述的是 2026-12-19 之前的 LC 文本; 8 处均已按规约的读法确定并改入 LC (2026-12-19, 编号 S1-S8 对应下面第 1-8 条). 其中第 2 条定为: `Paused` 中的 `PauseVm` 与 `Running` 中的 `ResumeVm` 回 `Ok`; 二者在 `Stopping` 中回 `ShuttingDown`, 在 `Configuring` 中回 `InvalidState`. 第 1 条的采集细节仍归时钟专题, 第 7 条由实现负责.

1. **Stage 2 的 TSC 采集由谁执行 (LC §4.1)**: 原文说 "各已停靠 vCPU 在本地线程采集 TSC". 若在 Stage 2 时才让 vCPU 采集, `vmm-main` 就要等 vCPU 回应, 既不是原子步, 也在等待图中引入了 `vmm-main -> vcpu` 的边 (违反 C1). 规约按 "vCPU 在停靠时采集并随 `Parked(epoch)` 一并上报" 处理, 使 Stage 2 保持原子且不等待. 最终方案待时钟专题决定.
2. **不匹配状态下的请求怎么回复**: LC 没有说明 `Paused` 中收到 `Pause`、`Running` 中收到 `Resume`、`Stopping` 中收到 `Pause`/`Resume` 时如何回复. 规约一律立即回复且不改变任何状态 (`Paused` 中的 `Pause` 回 `Ok`, 其余拒绝或空操作). 性质只依赖 "恰好回复一次且不改状态", 具体错误种类需在 API 层确定.
3. **`Busy(Resuming)` 是否存在**: LC §7.1 列出该状态, §4.3 也说 `PowerOffVm` 在 `Busy(Resuming)` 中被拒绝; 但 §4.2 的恢复步骤全部是非阻塞写 (写槽、唤醒、按值发送 `Core`), 没有任何需要等待的完成条件. 第 1 步把 `Resume` 建模为一个原子动作, 因此 `Busy` 只有 `Pausing`. 第 2 步加入 Worker 后, 除非 `Resume` 需要等 Worker 确认, 否则仍不需要 `Resuming`.
4. **抢占时对 `SlowExitPending` vCPU 的 "中断结果" 应答 (LC §4.3 第 3 条)**: 规约不做特殊应答, `vmm-main` 在 `Stopping` 中照常服务慢路径 (含同一指令剩余的分段), 直到 vCPU 在 `EINTR` 读到 `Exit`. 这与当前代码一致, 且已能收敛 (`LivenessNoStopTimer.cfg`). 若实现确实要用特殊应答提前中断, 需要说明半条指令被丢弃在停机时可以接受.
5. **停靠中的 vCPU 被新的 `Park(e')` 唤醒后做什么 (LC §2.2)**: 场景是上一轮被 `Resume` 中止后又立刻 `Pause`, 而 vCPU 还没来得及醒来. LC 只说醒来的条件, 没说之后的动作. 规约按 "直接按新目标处理" (再次上报 `Parked(e')` 并睡眠, 不进入 `KVM_RUN`). 先进入 `KVM_RUN` 再因新 kick 留下的 `immediate_exit = 1` 返回 `EINTR` 也是对的.
6. **epoch 必须两侧都用到**: vCPU 的等待条件应是 "`RunTarget` 不等于自己停靠时的 `Park(e)`", `vmm-main` 只计入等于当前 `epoch` 的 `Parked` 回执. `NegNoEpoch.cfg` 去掉后者的检查, 得到中止后立即再次暂停时把上一轮的旧回执算进本轮的反例 (违反 C4).
7. **kicker 注册前发起 `Pausing` 的竞态 (实现注意, 未建模)**: 若某 vCPU 的 `Started { kicker }` 回执还没被处理就开始 `Pausing`, 对它的 kick 发不出去; 若 guest 正停在内核 `HLT`, 它永远不会返回 `EINTR`, `Pausing` 只能靠等待者超时报告, 本身无法完成. 已实现: 收到 `Started` 时, 只要目标槽不是 `Run` 就补 kick (`machine/run.rs` `VcpuHandle::started`), 由测试 `a_target_set_before_the_vcpus_report_in_reaches_them_all` 覆盖. 规约从全部 kicker 已注册的 `Running` 开始, 看不到这个窗口.
8. **vCPU 上报 guest 退出后的状态**: LC §2.2 与 §7.1 的 vCPU 状态表没有覆盖 "已上报 `Stop`, 正在等 `Exit`" (代码中是 `wait_for_exit`). 规约加了 `Held` 状态. 在 `Pausing` 中它不会停靠, Stage 1 因此不会完成, 但 `vmm-main` 处理该回执时必然抢占进入 `Stopping`, 所以没有问题. 若以后实现 `error_hold`, 这个状态还需要能响应 `Park`.

## 7. 第 2 步: Worker 与内存 retire (virtio 之后)

范围见 LC §7: 新增 C5、C6、C10、C12, 补全 C4 与 C14 的 Worker 部分, 以及 LC §7.2 的负例 b、d. 现有规约要改的地方:

- `Stage1Complete` 目前只有 `parkedSeen = Vcpus` 一个合取项, 加上 "全部 Worker 归还 `Core`" 与 `retires = {}`;
- `StopWith` 在抢占时还要给 Worker 发 `Exit`;
- `RecvExited` 的执行体集合加上 Worker;
- `C4_AllParked` 与 `C14_RunningTargets` 中已注明要补的部分.

在此之前, 代码中 Worker 的停靠, 以及它与 retire 的配合, 没有规约依据, 只能靠测试 (retire 本身的规约见 `docs/specs/q5/`).
