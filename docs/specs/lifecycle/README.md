# 静止与停机 (`QuiesceAndStop`) TLA+ 规约与 TLC 检查记录

> 规约文件: `docs/specs/lifecycle/QuiesceAndStop.tla`. 依据: `docs/drafts/lifecycle-concurrency.md` (下称 LC) §2、§4、§6、§7. 参与者是 `vmm-main`, `N` 个 vCPU, `M` 个设备 Worker, `Pause` 等待者与内存 retire. vCPU 部分已实现 (2026-12-21), Worker 部分已实现 (2026-12-22); 内存 retire 还没有代码 (§7).

## 1. 范围

- **包含**: vCPU 单循环收敛 (多段慢路径、`immediate_exit`、只在 `EINTR` 读 `RunTarget`、`Parked(epoch)` 回执), `Pausing` 两阶段静止 (Stage 2 为一个原子动作), 多等待者各自超时, `Resume` (从 `Paused` 恢复, 以及从 `Pausing` 显式中止), `PowerOffVm` 准入 (在 `Pausing` 中拒绝), `ShutdownVmm` / 宿主信号 / guest 退出抢占合流进入 `Stopping`, `Stopping` 收敛 (`AllExited` 门控 munmap, `StoppingTimeout` 跳过 munmap); Worker 借还 `Core`, 设备的启用, 复位与故障, 门铃, Worker panic, 停机前落盘; 内存 retire 与暂停的配合.
- **不包含**: 建机 (同步完成, 规约从 `Running` 开始, 见 `docs/lifecycle.md` §2.2); C6 (见 §3 第 10 条); `error_hold` / `ErrorHeld`; `Busy(Resuming)` (见疑点 3); Handover.

## 2. 模型与实现的对应关系

除 Stage 2 的时间锚点与 PIT 停表外, vCPU 与等待者的动作都已有对应代码 (2026-12-21). Worker 的动作见本节末尾.

规约证明的是协议, 不是代码. `lifecycle/exhaustive_tests.rs` 用真实的决策层代码与 `devices/custody.rs` 配上与本规约相同的 vCPU 与 Worker 模型 (不含分段 I/O, 信号投递, 请求与门铃), 跑遍有限次请求的全部顺序: 2 个 vCPU 无设备, 以及 1 个 vCPU 加 1 个设备. 逐步检查 C1、C2、C4、C7、C8、C10、C13、C14、C15、C17, 以及 C9 中 "每个请求要么立即答复一次, 要么开始等待进行中的暂停". C9 的其余部分 (等待者恰好被答复一次) 与 C11 归外壳的 `pause_waiters.rs`, 由它自己的测试检查.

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
| `C1_NoStuck` | C1 | 不变量 | 除合法静止 (`Paused`、已退出、guest 正常运行且无待处理事项) 外, 总有一个协议动作 (`ProtocolNext`: 线程、`vmm-main`、等待者的定时器, 不含环境请求, guest 行为与停机定时器) 可执行. 见建模简化 6 |
| `C2_ExitAbsorbing` | C2 | 动作性质 | `target[v] = Exit` 后永不改变 |
| `C3_ConvergedAtEintr` | C3 (安全部分) | 不变量 | 读 `RunTarget`、停靠或退出时当前指令已无剩余分段 |
| `C4_AllParked` | C4 (vCPU) | 不变量 | `Paused` 下全部 vCPU `Parked` 于当前 `epoch`, 无在途分段、应答或慢路径回执 |
| `C7_StoppingTargets` + `C7_Monotone` | C7 | 不变量 + 动作性质 | `Stopping` 后全部槽为 `Exit`、事实非空且只增; 不会离开 `Stopping`/`Exited`; 已停靠 vCPU 在 `Stopping` 中只会直接退出 |
| `C8_UnmapGated` | C8 | 不变量 | munmap 必有 `AllExited` 且全部 vCPU 与 Worker 已退出; `StoppingTimeout` 后绝不 munmap |
| `C9_ReplyOnce` | C9 (安全部分) | 不变量 | 每个等待者 `Done` 时恰好回复 1 次, 之前 0 次; 等待者只存在于 `Pausing`; 其它请求回复数等于发送数 |
| `C11_TimeoutOnlyReplies` | C11 | 动作性质 | 等待者超时的那一步不改变 `vm`、`epoch`、`target`、kick、`parkedSeen`、事实与其它等待者 |
| `C13_RejectedNoChange` | C13 | 动作性质 | `Pausing` 中处理 `PowerOffVm` 的那一步不改变状态、槽、事实与等待者 |
| `C14_RunningTargets` | C14 | 不变量 | `Running` (含中止后) 全部槽为 `Run`, 且 `vmm-main` 手上没有正常设备的 `Core` |
| `La_WaiterAnswered` | C9 (活性部分), LC §7.2 (a) | 活性 | 每个等待者最终得到回复 |
| `Lb_PausingEnds` | LC §7.2 (b) | 活性 | `Pausing` 最终进入 `Paused`、中止回 `Running` 或被抢占进入 `Stopping` |
| `Lc_StoppingEnds` | C7 活性部分, LC §7.2 (c) | 活性 | `Stopping` 最终退出 |

**Worker 与内存部分新增的性质**:

| TLA+ 性质 | LC 编号 | 形式 | 说明 |
| :--- | :--- | :--- | :--- |
| `C4_AllReturned` | C4 (Worker 与 retire) | 不变量 | `Paused` 下每个 Worker 空闲或已 panic, 其 `Core` 不在外, 通道中没有未处理的命令与报告 (panic 的 Worker 可能还有 `Exited`), 没有在途 retire |
| `C5_NoNewRetire` | C5 | 动作性质 | `Pausing` 中全部 `Core` 归还之后, 不再有新的 retire |
| `C10_CoresStay` | C10 | 动作性质 | `Pausing` 中已归还的 `Core` 不再借出, 刚到达的也不立即再借出 |
| `C15_Flushed` | C15 (新) | 不变量 | 以 `AllExited` 结束时, 每个后端都由它的 Worker 落过盘, 除非该 Worker panic. 落盘本身可能失败, 代码只记日志 |
| `C16_NoLostRequest` | C16 (新) | 不变量 | Worker 不会在有请求, 却没有任何东西会叫醒它时睡眠 |
| `C17_CommandsFit` | C17 (新) | 不变量 | Worker 只会读到当前状态下有意义的命令. 实现中这些分支可以写 `unreachable!` |
| `Ld_ResetEnds` | - | 活性 | 复位总会完成, 除非 VM 先停机 |
| `Le_RetireEnds` | C12 | 活性 | retire 总会完成, 除非 VM 先停机. 这要求空闲的 Worker 也响应 `Revoke` |

公平性: 线程动作、`vmm-main` 的各消费动作、`Stage2`、各等待者定时器取弱公平 (`WF`); guest 行为 (`GuestSlowExit`、`GuestExit`) 与环境请求不公平; `StoppingTimeout` 由常量 `FairStoppingTimeout` 决定是否公平. `LivenessNoStopTimer.cfg` 去掉停机定时器的公平性, 用来证明 `Stopping` 仅靠 `AllExited` 也能结束 (vCPU 不会卡在等 `vmm-main`).

Worker 取弱公平; `FairWorkers = FALSE` 模拟 Worker 卡死在宿主存储上, 此时仍要求每个等待者得到回复, 停机靠 `StoppingTimeout` 结束. Worker 出错, panic 与发起 retire 不公平. `RetireClear` 取强公平, 原因见 §3 第 10 条.

### Worker 部分

核心是**所有权而不是状态标记**. Worker 只在被要求时 (`Return`) 归还 `Core`, 复位与暂停用同一个命令. `Core` 到达 `vmm-main` 时, 如何处理只看当时的状态, 不看当初为什么要它:

| 到达时的状态 | 处理 |
| :--- | :--- |
| `Stopping` | 随 `ExitWith` 交还 Worker 落盘 |
| 设备在复位 | 拆出后端, 复位完成 |
| `Running`, 设备正常 | 立即再借出 (暂停已被中止) |
| 其它 (`Pausing`, 或设备等待复位) | 留在 `vmm-main` |

因此 Worker 不需要 `epoch`. vCPU 需要它, 是因为 `Parked` 只是一条消息, 收到时 vCPU 可能早已被放行; 而 `Core` 在谁手里是事实, 不会过期.

| TLA+ 变量 | 含义 | 对应代码 |
| :--- | :--- | :--- |
| `dev` | 设备的状态: `Off` / `On` / `Resetting` / `Failed` | `virtio` 的 `Transport`, 归纳为 `devices/custody.rs` `Demand` |
| `held` | `vmm-main` 手上有什么: `Backend` / `Core` / `None` (在 Worker 或通道里) / `Lost` | `devices/custody.rs` `Holder` |
| `returning` | 已发 `Return`, `Core` 尚未到达 | `Holder::Recalled` |
| `ws` | Worker 的位置: 空闲, 循环开头, 处理请求, 睡眠, 设备出错, 已退出 | `worker.rs` `run` / `serve` / `wait` |
| `cmd`, `rep` | 命令与报告的 FIFO | `worker.rs` `Command`, `WorkerReport` |
| `work`, `bell` | 队列中有未处理的请求; 门铃 eventfd 已触发 | avail 环; `WorkerHandle::doorbell` |
| `retire`, `revoking` | 每个 retire 的进度; 还没撤销投影的 Worker | 基线没有使用者; `crates/memory/src/retire.rs` |

代码不为每个动作各写一段处理, 而是在状态变化后反复调用 `custody::next_move`, 直到无事可做. 上面 "`Core` 到达时" 的表, 以及下面的 `ReturnAll`, `LendAll`, `ExitAll`, 都是这个函数的特例. `vmm-main` 手上本来就有 `Core` 或后端的设备不会有报告, 由 `RunningMachine::set_target` 代它上报 `Parked`; 决策层因此对 vCPU 与 Worker 一视同仁, 这里的 `epoch` 只用来丢弃被中止的那一轮.

| TLA+ 动作 | 含义 |
| :--- | :--- |
| `ReturnAll` / `LendAll` / `ExitAll` (辅助) | 开始暂停时要回全部 `Core`; 恢复或中止时借出; 停机时让全部 Worker 退出, 并带上 `vmm-main` 手上的后端 |
| `DriverOk(m)`, `DriverReset(m)` | 驱动启用, 复位设备, 是 `ServeSlow` 的两种访问. `Pausing` 中启用只组成 `Core`, 不借出 |
| `GuestNotify(v, m)` | 驱动提交请求并敲门铃 (`ioeventfd`, 不经过 `vmm-main`) |
| `RecvCore`, `RecvFailed`, `RecvWorkerExited`, `RecvRetire`, `RecvRevoked` | `vmm-main` 处理报告 |
| `WorkerCommand`, `WorkerServe`, `WorkerDone`, `WorkerWake` | Worker 的循环: 先看命令, 再处理一个请求, 没有事就睡眠 |
| `WorkerFail`, `WorkerPanic`, `WorkerRetire` | 驱动违规; panic; 请求拔出内存 (virtio-mem) |
| `RetireClear(i)`, `RetireDone(i)` | 宽限期与租约结束; 投影也已撤销, 提交 |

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
10. **retire 的屏障是一步**: "宽限期结束且租约归零" 建模为 "没有 Worker 在处理请求", 细节由 `docs/specs/q5/` 覆盖. 真实的宽限期只等开始时已有的读者, 不会被后来的请求推迟; 模型不记录这一点, 所以用强公平代替. C6 (`online` 时不等待宽限期) 在这个粒度上看不到, 由类型保证 (`QsbrReader` 与 `OnlineReader`).
11. **每个 Worker 都有投影要撤销**: 基线不启用 fixed buffer, 实际没有; 这是更难的情况.
12. **提交请求与敲门铃是一步**: 若 vCPU 恰好停在两者之间, `Core` 再次借出后的扫描会看到请求. EVENT_IDX 的 "启用通知后再看一眼队列" 也并入 `WorkerServe`.
13. **等待输入不算在途 I/O**: 控制台的 Worker 在 `poll` 中等输入, 随时能被命令叫醒, 不需要取消或回退游标. 以后用 `io_uring` 接收 (LC §3.4 的 "等待事件" 类) 时需要重新考虑.
14. **`Stopping` 中的设备访问不改变设备**: 实现中寄存器仍会变化, 但 `next_move` 不再发出命令, 所以 `Return` 不会排在 `Exit` 之后.

## 4. 运行方法

需要 Java 11+ 与 `tla2tools.jar` (默认 `$HOME/.local/lib/tla2tools.jar`, 可用 `TLA2TOOLS` 覆盖). 可以只跑部分配置, 额外的 JVM 参数用 `TLC_JAVA_OPTS` 传入:

```bash
cd docs/specs/lifecycle
./run.sh                       # all configurations
./run.sh Safety.cfg NegNoEpoch.cfg
```

同时运行 `JOBS` 个配置 (默认 6), 平分全部 CPU; 每个 JVM 的堆上限是 16 GiB, 可用 `TLC_JAVA_OPTS` 改.

日志在 `out/<配置名>.log` (已由 `.gitignore` 忽略). `run.sh` 传 `-noGenerateSpecTE`, 不会在规约旁生成 `*_TTrace_*` 文件.

## 5. 检查结果

- **工具版本**: `TLC2 Version 2026.12.16.022133 (rev: 7c00e6c)` (tla2tools v1.8.0), OpenJDK `21.0.13.1`, Linux `7.0.0-44-generic` x86_64, 192 个 worker 线程.
- **规模**: `Vcpus = {v1, v2}`, `Waiters = {w1, w2}`, `MaxFrags = 2`, `MaxResumes = 2` (环境上限见 §3 第 1 条). 这是 vCPU 部分的配置, `Workers` 与 `Retires` 为空.
- **Worker 部分的规模**: `Vcpus = {v1}`, `Waiters = {w1, w2}`, `Workers = {m1}`, `Retires = {i1}`, `MaxFrags = 1`, 停机请求只有 `PowerOffVm` (guest 退出仍可在任意状态触发停机); 各配置的差别见下表. 两个 vCPU 与两个 Worker 不同时出现, 否则状态太多.
- 全部 26 个配置共约 2 分钟.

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

Worker 与内存部分 (2026-12-22):

| 配置 | 改动 | 预期 | 实际 | 不同状态数 | 耗时 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `WorkerSafety.cfg` | - (全部不变量与动作性质) | 通过 | 无错通过 | 6,860,460 | 23s |
| `WorkerTwoVcpus.cfg` | 2 个 vCPU, 1 个等待者, 无 retire | 通过 | 无错通过 | 4,907,507 | 14s |
| `WorkerTwoWorkers.cfg` | 2 个 Worker, 1 个等待者, 无 retire | 通过 | 无错通过 | 20,611,301 | 1min 05s |
| `WorkerLiveness.cfg` | 无 retire (活性 a/b/c/d) | 通过 | 无错通过 | 415,209 | 19s |
| `WorkerLivenessRetire.cfg` | 1 个等待者 (活性 b/c/d/e) | 通过 | 无错通过 | 1,255,251 | 1min 10s |
| `WorkerLivenessStuck.cfg` | `FairWorkers = FALSE` (活性 a/c) | 通过 | 无错通过 | 1,255,251 | 1min 09s |
| `WorkerLivenessNoStopTimer.cfg` | `FairStoppingTimeout = FALSE` (活性 c) | 通过 | 无错通过 | 415,209 | 17s |
| `NegLendInPausing.cfg` | `LendInPausing = TRUE` (LC §7.2 负例 b) | 违反 C10 | 违反 `C10_CoresStay` | 470 | 0s |
| `NegIdleIgnoresRevoke.cfg` | `IdleAnswersRevoke = FALSE` (负例 d) | 死锁 (C1) | 违反 `C1_NoStuck` | 678,946 | 3s |
| `NegIdleIgnoresRevokeLiveness.cfg` | 同上, 只查活性 | 违反活性 (b) | 违反 `Lb_PausingEnds` | 1,155,723 | 22s |
| `NegKeepLateCore.cfg` | `RelendLateCore = FALSE` | 违反 C14 | 违反 `C14_RunningTargets` | 20,051 | 1s |
| `NegNoScan.cfg` | `ScanOnActivate = FALSE` | 违反 C16 | 违反 `C16_NoLostRequest` | 117,013 | 1s |
| `NegExitWithoutCore.cfg` | `ExitWaitsForCore = FALSE` | 违反 C15 | 违反 `C15_Flushed` | 295,177 | 2s |
| `NegPauseIgnoresRetires.cfg` | `PauseWaitsForRetires = FALSE` | 违反 C4 | 违反 `C4_AllReturned` | 982,595 | 4s |
| `NegDeadWorkerRevokes.cfg` | `DeadWorkerRevokes = FALSE` | 死锁 (C1) | 违反 `C1_NoStuck` | 135,525 | 1s |

`Workers` 与 `Retires` 为空时, `Safety.cfg` 的状态数与加入 Worker 之前完全相同 (1,674,402), 说明 vCPU 部分没有被改动.

负例找到反例就停, 多 worker 下每次运行的状态数和反例长度会略有不同. 通过的配置状态数固定.

### 证明力的边界

- C11、C13, 以及 C9 中非 `Pause` 请求的部分, 在正例中由动作的写法直接成立. 规约只是写明约定, 并能识别违反它的写法; 代码是否遵守, 由 §2 所述的测试检查.
- `C1_NoStuck` 只要求有某个动作可执行, 所以一个执行体可能掩盖另一个已卡住的. 单个复位, retire 与暂停是否结束, 由活性性质检查.
- 用 TLC 的 `-coverage` 确认过 `Safety.cfg` 中每个协议动作都执行过, 不是因为动作走不到而通过 (2026-12-18). `WorkerSafety.cfg` 同样如此 (不启用的 `ReqShutdownVmm` 与 `HostSignal` 除外), 并另外确认了几种少见的状态能够到达, 例如带着已丢失的设备进入 `Paused`, 第 2 轮暂停时收到第 1 轮要回的 `Core` (2026-12-22).

### 反例摘要

1. **`NegSingleReentry` (13 步)**: `w1` 发起 `Pausing(1)`; `v1` 执行跨页 MMIO, 第 1 段转为慢路径; kick 到达 (`immediate_exit = 1`); `vmm-main` 应答第 1 段; `v1` 只重入一次, 把第 2 段当作已收敛, 读到 `Park(1)` 后停靠, 此时 `frags = 1` (指令做了一半); `v2` 正常停靠; Stage 1 满足, 进入 `Paused`. `C4_AllParked` 中的 `frags = 0` 不成立. (若把 `C3_ConvergedAtEintr` 也加进这个配置, 会在 `v1` 错误收敛的那一步就报错.)
2. **`NegNoServeInPausing` (7 步)**: `Pausing` 期间两个 vCPU 各有一个慢路径在等应答, `vmm-main` 不服务; 唯一的等待者超时后, 没有任何协议动作可执行, 只能等外部请求来解救. `NegNoServeLiveness` 用活性 (b) 得到同样的结论: `Pausing` 永远停在原地.
3. **`NegTimeoutResume` / `NegTimeoutStop` (3-5 步)**: 等待者超时的那一步把 `vm` 改成了 `Running` (或 `Stopping`), 违反 C11.
4. **`NegAbortDropsWaiters` (3 步)**: `Pause` 后立即 `Resume` 中止, `w1` 的 `ReplyToken` 被丢弃而没有回复 (`wReplies = 0`), 违反 C9.
5. **`NegPowerOffInBusy` (3 步)**: `Pausing` 中的 `PowerOffVm` 被接受并把状态改成 `Stopping`, 违反 C13.
6. **`NegNoEpoch` (13 步)**: 第 1 轮中 `v1` 已停靠并发出 `Parked(1)`, 但 `vmm-main` 处理它之前先收到 `Resume` 中止; 随后第 2 轮 `Pausing(2)` 开始, 旧的 `Parked(1)` 被算进第 2 轮; `v2` 停靠后 Stage 1 误判完成, 进入 `Paused` 时 `v1` 还没在第 2 轮停靠. 这说明 `park_epoch` 是必要的, 不只是方便诊断.

7. **`NegLendInPausing` (4 步)**: 暂停开始后, vCPU 收尾时写 `DRIVER_OK`, `vmm-main` 把 `Core` 借给 Worker. 已经不需要等的设备又要等了.
8. **`NegIdleIgnoresRevoke` (16 步)**: Worker 请求拔出内存, 随后设备被复位, Worker 归还 `Core` 后空闲. 它不理会 `Revoke`, 于是 retire 永远不结束. 不需要暂停就会发生; 有暂停时, `Pausing` 永远不结束.
9. **`NegKeepLateCore` (8 步)**: 暂停后立即中止, `Core` 在中止之后才到达并被留下. VM 在运行, 设备却没有人服务.
10. **`NegNoScan` (12 步)**: 门铃与 `Return` 同时到达. Worker 醒来时清掉门铃, 先处理 `Return`; 再次得到 `Core` 后直接睡眠, 门铃已清, 请求无人处理.
11. **`NegExitWithoutCore` (14 步)**: 停机时 `Core` 正在归还途中. Worker 空手收到 `Exit`, 没有落盘就退出.
12. **`NegPauseIgnoresRetires` (17 步)**: Worker 请求拔出内存后 panic. vCPU 已停靠, 没有 `Core` 在外, 但 retire 仍在途就进入了 `Paused`.
13. **`NegDeadWorkerRevokes` (12 步)**: 同样是请求拔出后 panic. `Revoke` 发给了已经不在的 Worker, retire 永远等它.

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

以下是 Worker 部分新发现的 (2026-12-22), 均已按规约的读法改入 LC:

9. **控制方式由目标槽改为命令队列 (LC §3.3)**: 原设计与 `RunTarget` 同构: 目标槽 (`Active` / `Park` / `Exit`) 加 `epoch`, 另有传递 `Core` 的消息. 两条通道有先后问题, 而且现有代码已经用命令队列完成启用与复位. 规约只用一个 FIFO, `Return` 一个命令同时服务复位与暂停, 不需要 `epoch`. 代价是暂停被中止时, 正在归还的 `Core` 要多往返一次.
10. **停机时谁来落盘**: LC §4.3 说 "已归还 `Core` 的直接收到 `Exit` 并退出", 这样后端在 `vmm-main` 手上, 谁也不会落盘: `vmm-main` 不能阻塞, Worker 手上没有东西. 规约让 `Exit` 带上 `vmm-main` 手上的后端; `Core` 正在归还途中时, 等它到达再发.
11. **设备出错时 `Core` 留在 Worker**: 若出错时主动归还, `vmm-main` 可能同时发出 `Exit`, 又回到第 10 条的问题. 规定只在收到 `Return` 时归还后, 每个到达的 `Core` 都是要来的.
12. **Worker panic 时的 retire**: 投影随它的 `io_uring` 一起消失, 应算作已撤销, 否则 retire 与暂停都会卡住 (`NegDeadWorkerRevokes`).
13. **C5 的前提**: LC §5.3 的理由是全部 Worker 停靠后没有人能发起 retire. 这只在 retire 由 Worker 发起时成立. 若以后 vCPU 的访问也能发起 (如 ACPI 弹出内存条), 尚未停靠的 vCPU 会使它不成立; 届时应像 `DRIVER_OK` 一样把它推迟到 `Resume`.
14. **独立评审 (Gemini Neon, 2026-12-22)**: 没有发现协议错误. 据其意见, `WorkerPanic` 放宽到任何尚未退出的状态 (原来只在处理请求时), 并收紧了 C1 (不再计入停机定时器), C10, C17 与 `Le_RetireEnds`; 改后全部重新检查通过. 空闲的 Worker panic 时, 即使后端在 `vmm-main` 手上, 设备也算丢失, 不再落盘.

## 7. 尚未实现的部分

- **内存 retire**: 基线没有使用者. 加入时需要 `Revoke` 命令 (空闲的 Worker 也要响应), `Pausing` 等待在途的 retire, 并由 `vmm-main` 定时查看宽限期是否结束, 因为 Worker 不会通知它.
- **Stage 2** 的时间锚点与 PIT 停表归时钟专题.
