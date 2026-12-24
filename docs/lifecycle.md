# VMM 的状态模型设计

> 在无穷维空间中选择了这种设计, 体现了作者什么样的观点呢..

本文描述目标模型, 其中一部分还没有实现, 见 §5. 执行体之间的并发协议与不变量编号 (C1-C14) 见 `docs/drafts/lifecycle-concurrency.md`, 其形式化规约见 `docs/specs/lifecycle/`.

## 1. 类型分类

项目建模 VMM 的方法论是**类型驱动**. 我们先对这些类型做个分类, 来加深认识:

**纯数据**

纯粹的数据. 可克隆, 可比较, 可存入快照. 数据有了, 没了, 不意味着什么.

**所有者 (Owner)**

关联某种资源. 不可克隆. Drop 可能仅请求停止, 不保证资源彻底干净释放.

**证明 (Proof)**

零大小类型 (ZST) 或生命周期借用. 不可伪造, 只能由特定操作产生. 作为能力的凭证传递, 在编译期保证前置条件.

## 2. 状态按维度拆解

接着, 我们按维度拆解状态, 用嵌套来表达跨维度的约束.

### 2.1 当前进程与 VM 的关系

```rust
pub enum Vmm {
    /// Initial phase: accepting configuration edits before building the VM.
    Configuring(..),
    /// Reading a snapshot, or receiving incoming migration or live-upgrade state; does not own
    /// execution yet.
    Importing(..),
    /// Exclusively owns the VM execution and backend resources.
    Owned { guest: Guest, .. },
    /// Irreversible teardown ramp: reclaiming Owners, flushing backends, collecting ExitFacts.
    Stopping(..),
    /// Frozen on unrecoverable/inconsistent fault (when error_hold policy is enabled),
    /// holding the scene for external inspection until ShutdownVmm.
    ErrorHeld(..),
}
```

这里刻意**不设** `Stopped` 等正常驻留终态:
- 正常停机, 或未配置 `error_hold` 策略时的异常停机, 在 `Stopping` 收敛完毕后直接把完整的退出事实 (`ExitFacts`) 写入日志并退出 VMM 进程.
- 热升级或热迁移在越过提交点交出所有权后, `Owned` 被按值消耗, 旧进程释放本地句柄后直接收尾退出, 编译期保证不会再对已移交的后端执行刷盘或设备重置.
- 只有配置了 `error_hold` 策略且命中不可恢复或状态不一致错误时, 进程才停留在 `ErrorHeld` 终态等待外部介入排障; 排障结束后由 `ShutdownVmm` 解除冻结并退出进程.

### 2.2 机器的运行状态

仅当进程处于 `Vmm::Owned` 时, 才存在机器运行状态:

```rust
pub enum Guest {
    /// vCPUs are actively scheduled and executing.
    Running { machine: Machine, .. },
    /// vCPUs and device DMA are quiesced; memory and device states stay resident
    /// and ready to resume, snapshot, or export.
    Paused { machine: Machine, .. },
    /// Executing a machine-wide mutually exclusive transition (e.g. Pausing, Saving, Resetting)
    /// that will return to Running or Paused; main loop only accepts a subset of requests.
    Busy(..),
}
```

由于不可逆的停机拆到了顶层 `Vmm::Stopping`, `Guest::Busy` 的职责保持纯粹: 它只表达**完成后仍留在 `Owned` 内的互斥变更**.

`Busy` 只用于推进依赖其他执行体 (§2.3) 的操作, 例如 `Pausing` 要等每个 vCPU 停靠. 只依赖宿主内核且耗时有界的操作 (例如建机) 同步执行, 不设 `Busy` 状态: 期间到达的请求与信号只是推迟, 不会丢失. 建机实测 11-17 ms (1 到 128 个 vCPU). 恢复运行 (`ResumeVm`) 也没有 `Busy` 状态, 因为它的每一步都不需要等待.

宿主操作可能耗时到秒级或无限挂起时, 就不能再同步执行, 需要交给后台任务并增加对应的 `Busy` 状态. 已知的候选: 大内存预分配或 hugetlb 预留, VFIO DMA 映射, 打开可能挂起的存储 (如 NFS). 快照的读写已经这样做, 对应的状态是 `Saving` 与 `Importing`, 执行方式见 `docs/drafts/threading.md` §5.

"已构建但从未运行" 与 "冷恢复完成" 不单设状态, 统一为 `Guest::Paused`. 因此 `StartVm` 就是 `BuildVm` 加 `ResumeVm`, 构建之后只需 `ResumeVm`. 实现也是如此: 新机器的执行体一律从停靠开始, 不论来自配置还是快照.

```mermaid
stateDiagram-v2
    [*] --> Configuring
    Configuring --> Owned: BuildVm / StartVm
    Configuring --> [*]: ShutdownVmm

    [*] --> Importing
    Configuring --> Importing: RestoreVm
    Importing --> Configuring: Restore failed
    Importing --> Owned: Restored / Takeover committed
    Importing --> [*]: Abort / ShutdownVmm

    state Owned {
        Running --> Busy: PauseVm / ResetVm
        Paused --> Busy: SaveSnapshot / ResetVm
        Busy --> Paused: Quiesced / Saved or failed to
        Busy --> Running: ResumeVm (calls off a pause) / Reset done
        Paused --> Running: ResumeVm
    }

    Owned --> [*]: Handover / Migration committed
    Owned --> Stopping: PowerOffVm (not while Busy) / ShutdownVmm / Signal / Guest exit / Fault
    Owned --> ErrorHeld: Fatal fault (with error_hold)
    Stopping --> [*]: Converged (log ExitFacts)
    Stopping --> ErrorHeld: Teardown fault or timeout (with error_hold)
    ErrorHeld --> [*]: ShutdownVmm
```

对外的 `VmState` 是上述状态的扁平投影: `Configuring`, `Importing`, `Running`, `Pausing`, `Paused`, `Saving`, `Resetting`, `Stopping`, `ErrorHeld`. `Busy` 按正在进行的操作显示为 `Pausing`, `Saving` 或 `Resetting`.

### 2.3 谁在推进状态

状态只由一个线程推进, 其他执行体向它上报事实, 并按它给出的目标行动:

| 执行体 | 职责 | 持有 |
| :--- | :--- | :--- |
| `vmm-main` | 唯一推进状态的线程; 模拟设备, 应答 vCPU 的慢路径退出 | 整台机器: `KvmVm`, `HostMemory`, 设备, 每个 vCPU 的 `RunTarget` 写端 |
| `vcpu-N` | 运行 guest, 把慢路径退出与 guest 事件转发给 `vmm-main` | 自己的 vCPU fd, `RunTarget` 读端 |
| 设备 Worker (`disk-*`, `console-*`) | 驱动一个设备的 I/O | 运行期借入的设备 `Core`, 停靠时交还 |
| `api-server`, `signals` | 把请求与信号送给 `vmm-main` | 请求与信号的发送端, 以及 API 连接; 不持有机器的任何部分 |
| `console`, `logger` | 执行可能阻塞的写 | 各自的输出 |
| `snapshot` | 读写快照文件, 只在保存或恢复期间存在 | 保存: guest 内存的 memfd 与磁盘 fd 的副本, 以及机器状态的数据; 恢复: 正在建立的内存 |

全部线程的清单在 `crates/threads`, 每个线程只能使用各自需要的系统调用 (`docs/drafts/seccomp.md`).

- **`vmm-main` 的主循环从不等待其他执行体或外部进程**. 其他执行体可以等待它, 所以等待关系不会成环 (C1). 主循环结束后的收尾可以等待, 但必须有时限.
- **`vmm-main` 向 vCPU 下发目标, 而不是命令**. 每个 vCPU 有一个 `RunTarget` 槽 (`Run(paused)`, `Park(epoch)`, `Exit`), vCPU 总是按最新的值行动, 被覆盖的旧目标不需要撤销. `Exit` 是最终值, 写入后不再改变 (C2). `epoch` 标识是哪一轮暂停, 使上一轮迟到的停靠回执不会算进这一轮. `paused` 是 guest 的 TSC 应略去的周期总数.
  - 设备 Worker 用命令队列, 因为要传递的是 `Core` 的所有权. 整机的目标相同, 由 `vmm-main` 按 `Core` 在谁手里换算成命令 (`docs/drafts/virtio.md` §2).
- **决策与副作用分开**. 状态转移是纯函数, 产出效果列表, 由外壳依次执行. 答复请求也是一种效果, 或者由转移后的状态决定 (§3.5).
  - **准入与分发是同一张表**: `Vmm::on_request` 对 (状态, 请求) 穷举匹配, 每一格要么转移, 要么拒绝. 新增状态或请求时, 没有决定准入就无法编译.
  - **决策层不读时钟**: 当前时间随输入传入. 会改变状态的期限 (停机超时) 记在状态里, 到期作为输入送回; 只影响答复的期限 (暂停的等待者) 归外壳.

## 3. 操作分类

对于运行期的各类操作, 我们统一从四个问题审视: **"在等什么"**, **"超时/中止的含义"**, **"状态中的位置"**, **"Shutdown 时"**.

### 3.1 整机层面互斥级变更

例如: `Pause`, `SaveSnapshot`, `ResetVm` (硬复位).

- **在等什么**: 等待 Host 侧受控执行体静止或完成重建. 以 `PauseVm` 为例分两步:
  1. **静止**, 需要等待, 三项全部满足才算完成:
     - 每个 vCPU 都已停靠: 当前指令已执行完, 没有在途的慢路径退出;
     - 每个 Worker 都已排空在途 I/O, 完成标脏, 并交还 `Core`;
     - 没有在途的内存 retire.
  2. **采集时间锚点并停表**, 只依赖宿主内核, 同步完成, 不需要等待. 完整的机器状态推迟到首次导出时才提取, 单纯的暂停与恢复不付这个代价.
- **超时/中止的含义**: 停顿可能因宿主存储或内核变慢而拖长, 这不代表状态已损坏, 所以超时只影响答复, 不影响机器 (C11):
  - 每个 `PauseVm` 最多等 1 分钟, 到期答复 `timed_out` 并列出还没停下的执行体, VM 继续暂停. 之后可以查询状态, 或再发一次 `PauseVm`.
  - 暂停途中的 `PauseVm` 加入同一次暂停, 各自计时.
  - 暂停途中的 `ResumeVm` 中止暂停, 回到 `Running`, 正在等待的 `PauseVm` 得到 `aborted`.
  - `ResetVm` 的超时语义留到实现时再定.
- **状态中的位置**: 位于 `Vmm::Owned { guest: Guest::Busy(..) }`, 独占整机状态转移, 完成后进入 `Paused` 或 `Running`. 期间照常应答 vCPU 的慢路径退出, 否则 vCPU 执行不完当前指令, 无法停靠. `PowerOffVm` 等 VM 级请求被拒绝为 `busy`, 且不改变任何状态 (C13).
- **Shutdown 时**: `ShutdownVmm`, 信号, guest 退出与故障都不能拒绝, 立即抢占并进入 `Vmm::Stopping`. 已停靠的执行体直接退出, 不先恢复运行. 正在等待的请求得到 `shutting_down`.

### 3.2 领域级变更

同一领域内互斥, 不同作用域互不阻塞. 例如: 块设备限流参数更新, 日志更新, 热插设备在 Host 侧的资源分配与 IOMMU/内存槽同步.

- **在等什么**: 仅等待目标子系统或设备后端在 Host 侧完成局部状态变更, 不依赖 Guest 响应, 也不要求整机其他子系统停顿.
- **超时/中止的含义**: 局部故障就地隔离. 失败或超时仅回滚该领域变更并向调用方返回错误, 不中断 Guest 运行 (唯有底层地址空间/IOMMU 映射出现不可恢复的半途不一致时, 才升级为整机故障).
- **状态中的位置**: 保持在 `Guest::Running` 或 `Guest::Paused` 内, 由所属领域的局部状态承载互斥, 不进入整机 `Guest::Busy`.
- **Shutdown 时**: 取消尚未提交的局部变更; 已打开或已绑定的后端资源随整机一并纳入 `Vmm::Stopping` 的排空与落盘集合.

内存 retire 是领域级变更中唯一会被整机暂停等待的一类: 暂停不回滚它, 而是等它自然完成. Worker 全部停靠后不会再有新的 retire, 在途的只减不增, 所以等待会结束. 具体规则见 `docs/drafts/lifecycle-concurrency.md` §5.

### 3.3 等待 guest

guest 可能永远不响应, 不阻塞 `Pause`/快照等. 例如: `PressPowerButton` (ACPI 协作关机), ACPI PCI 热拔等待 Guest 执行弹出确认, `virtio-balloon` / `virtio-mem` 请求 Guest 归还内存.

- **在等什么**: 等待不可信的 Guest OS 处理虚拟中断或队列请求并给出回应.
- **超时/中止的含义**: 超时仅代表 Guest 未配合, **不代表 VMM 异常**, 机器状态始终一致完好; 调用方可安全放弃, 重试, 或升级为强制手段 (如由协作关机升级为 `PowerOffVm`).
- **状态中的位置**: API 注入信号后即可返回 (或将挂起意图作为纯数据记录在对应设备/`Owned` 上), `Guest` 保持 `Running`; 期间若执行 `Pause` 或快照, 挂起意图随设备状态自然保留, 绝不阻塞整机暂停.
- **Shutdown 时**: 立即丢弃所有等待 Guest 的挂起意图与定时器, 不等待 Guest, 直接进入 `Vmm::Stopping`.

### 3.4 可中止的导出

例如: Precopy 热迁移脏页迭代, 本地热升级 (`Handover`) 提交前的状态同步.

- **在等什么**: 等待外部接收端接收状态及本端脏页收敛, 直至抵达所有权移交的提交点 (Commit Point).
- **超时/中止的含义**: 以提交点为界严格二分:
  - **提交点之前**: 本进程仍完整持有 `Vmm::Owned`. 网络超时, 对端失败或主动取消均可无损中止导出, 回收导出通道 (关闭脏页跟踪等辅助状态), VM 留在源端继续运行或保持暂停.
  - **提交点之后**: 目标端已接管控制权, 本进程的 `Owned` 被按值消耗, 不可再回退恢复; 本进程仅做本地句柄释放并直接退出.
- **状态中的位置**: 迭代期间位于 `Vmm::Owned` 内 (冻结内存布局调整等冲突的领域变更); 最终停机交接阶段短暂互斥静止, 提交后直接离开事件循环退出.
- **Shutdown 时**:
  - 提交点之前: 立即中止导出流, 转入 `Vmm::Stopping` 执行正常的本机停机与刷盘流程.
  - 提交点之后: 已脱离 `Owned`, 拒绝 VM 级关机请求; 若收到进程级 `ShutdownVmm`, 仅退出当前空壳进程, 绝不触碰已移交的后端资源.

### 3.5 何时答复

每个请求恰好得到一次答复 (C9). 答复成功时, 请求要的状态已经成立, 或者已经不可撤销:

| 请求 | 答复成功时 |
| :--- | :--- |
| `StartVm`, `ResumeVm` | 已经是 `Running` |
| `BuildVm` | 已经是 `Paused`. 对 `BuildVm`, `StartVm` 与 `RestoreVm`, 只要有 vCPU 或 Worker 的线程创建失败, 就答复 `internal`, 并停机; 其他失败都回到 `Configuring` |
| `PauseVm` | 已经是 `Paused`; 不能提前答复, 因为 `Pausing` 还可能被中止或抢占 |
| `SaveSnapshot` | 快照已经完整落盘, VM 又是 `Paused` |
| `RestoreVm` | 已经是 `Paused`, 若要求了 `resume` 则是 `Running` |
| `PressPowerButton` | 电源键中断已经发给 guest. guest 是否响应, 何时关机都不保证, 以进程退出为准; 还没启动完的 guest 可能收不到, 调用方可重试 |
| `PowerOffVm`, `ShutdownVmm` | 已经是 `Stopping` (没有机器时 VMM 直接退出); 停机是否完成以进程退出为准, 有无故障看退出码 |

- **重复请求可以安全重试**: `Paused` 时的 `PauseVm` 与 `Running` 时的 `ResumeVm` 立即成功.
- **不适用的请求立即失败**: `PressPowerButton` 只在 `Running` 时接受, 因为停着的 guest 无法响应; 其余状态答复 `invalid_state` (`Importing` 为 `busy`, 停机期间为 `shutting_down`). 对 `PauseVm`, `ResumeVm`, `PowerOffVm`, 还没有机器时答复 `invalid_state`, 停机期间答复 `shutting_down`, 都不改变状态.
- **等待者不属于状态**: 等待答复的请求不影响状态转移, 该答复什么由转移后的状态决定, 所以由外壳保管.
- **自带结果的操作由后台任务的结果答复**: `SaveSnapshot` 与 `RestoreVm` 的成败从状态看不出来. 外壳把请求与任务放在一起, 任务结束时, 二者作为同一个输入送回决策层, 由它答复并转移状态. 停机抢占时, 外壳取消任务并答复 `shutting_down`. 同一时刻最多一个这样的任务, 因为只有没有任务的状态才接受新的.
- 若以后 VMM 在 `PowerOffVm` 之后继续存活, `PowerOffVm` 应改为等停机完成再答复.

## 4. 关闭与复位操作设计

"关闭" 跨越 Guest OS, VM 实例资源 (`Owner`) 与 VMM 宿主进程三层边界, 需要用不同的动词操作显式区分前置条件与资源语义.

### 4.1 操作清单与演进规划

| 阶段 | 操作命名 | 有效状态范围 | 核心语义 |
| :--- | :--- | :--- | :--- |
| 基线 | `PressPowerButton` | 仅 `Vmm::Owned` (`Guest::Running`) | 向 ACPI 注入电源键事件, 请求 Guest OS 优雅关机; 注入即返回, 属于"等待 guest" |
| 基线 | `PowerOffVm` | `Vmm::Owned` 且非 `Busy` | 虚拟"拔电源线": 踢出所有 vCPU, 排空并 flush 块设备等后端, 进入 `Vmm::Stopping`; 在其他状态下明确拒绝以防管控误操作. 暂停卡住时, 可先用 `ResumeVm` 中止暂停, 或直接用 `ShutdownVmm` |
| 基线 | `ShutdownVmm` | `Vmm` 全部状态 (`SIGINT`/`SIGTERM`/`SIGHUP` 同义) | 关闭当前 VMM 进程: `Configuring`/`Importing` 下清理本地状态直接退出; `Owned` 下进入 `Vmm::Stopping`; `ErrorHeld` 下解除异常冻结并退出 |
| 后续 | `ResetVm` | 仅 `Vmm::Owned` | 硬复位机器: 经 `Guest::Busy(Resetting)` 停住 vCPU 并重置设备与寄存器, 复用已有 `VmFd`/内存/VFIO 映射重新引导, 不进入 `Stopping` |
| 后续 | `ShutdownWithStrategy` | 由前置条件指定 | 托管在 VMM 内的单调升级关机策略 (见 4.3) |

guest 发起的复位由 `RebootPolicy` 决定去向. 基线只有 `Exit`: 复位等同于 guest 退出, 进入 `Vmm::Stopping`. 原地复位随 `ResetVm` 一起实现.

**不提供 `KillVmm` API**: Linux 内核在进程退出时会自动关闭 fd 并回收 KVM 与 `iommufd`/VFIO 内核态映射; 用户态优雅关机比强杀多出的核心责任正是块设备缓存落盘 (如 qcow2 元数据防损坏) 与外部会话有序断连. 若管控面明确放弃落盘而追求毫秒级强杀, 直接向进程发送宿主 OS 的 `SIGKILL` 即可, 不在 API 中引入破坏一致性的布尔强制开关.

### 4.2 `Vmm::Stopping` 与时序无关的 `ExitFacts`

在多 vCPU 线程, 异步设备后端与外部信号并发交错时, 若只用单一 `StopReason` ("先到先得" 或强排全序覆盖), 结果要么依赖调度时序, 要么会丢失并发故障信息 (例如 Guest 正常触发 S5 关机后, 在刷盘阶段发生存储 I/O 错误).

因此 `Vmm::Stopping` 收集结构化的**退出事实集 (`ExitFacts`)**:

```rust
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExitFacts {
    /// Control-plane requests or host signals observed.
    pub host_triggers: BTreeSet<HostStopTrigger>,
    /// Guest-initiated system events reported by vCPUs (S5 poweroff, reset, crash, pvpanic, etc.).
    pub guest_events: BTreeSet<GuestExitEvent>,
    /// Runtime faults or teardown errors/timeouts observed before or during Stopping.
    pub faults: BTreeSet<FaultFact>,
}
```

关键不变量与代数性质:
- **交换律, 结合律, 幂等律**: `ExitFacts` 在并集操作下构成有限并半格 (`merge` 满足 `a ∪ b = b ∪ a`, `(a ∪ b) ∪ c = a ∪ (b ∪ c)`, `a ∪ a = a`). 无论各 vCPU 上报, 设备刷盘错误与 `ShutdownVmm` 请求以何种顺序交错到达, 收敛完成时得到的 `ExitFacts` 完全确定.
- **等待集合与完成证明**: `Stopping` 维护待退出的执行体集合 (`vCPU` 与异步设备任务), 全部回收后产生 `AllExited` 证明令牌; 若到达停机超时仍未收齐, 则向 `ExitFacts` 记入 `StoppingTimeout` 事实并结束等待.
- **`AllExited` 把守 guest 内存的释放 (C8)**: 只有持有该证明才能 `munmap` guest 内存, 并且要先释放设备与 `KvmVm`. 停机超时后拿不到证明, 可能仍有线程持有 guest 内存的地址, 此时跳过 `munmap`, 由内核在进程退出时回收.
- **停机不可逆 (C7)**: 停机期间到达的其他原因只并入 `ExitFacts`, 不重置期限, 也不离开 `Stopping`.
- **`vmm-main` 自己 panic 时, 整个进程退出**: 记日志后以非零码退出, 不由其他线程接管. 此时没有 `AllExited`, 所以 guest 内存不会被提前释放.
- **终结分流纯函数化**:
  - 决策层通过纯函数 `should_error_hold(&facts, &policy) -> bool` 判断去向: 仅当开启了 `error_hold` 且存在异常事实时进入 `Vmm::ErrorHeld`, 否则将完整 `ExitFacts` 记录到日志并由纯函数 `derive_exit_code(&facts)` 决定进程退出码.
  - 注意运行期致命错误若命中 `error_hold` (目的是保留内存与寄存器现场供 GDB/dump 排查), 应仅踢停 vCPU 冻结执行并直接转入 `ErrorHeld`, 避免经由 `Stopping` 释放内存映射与 `VmFd`.

### 4.3 演进预留: 单调升级策略 `ShutdownWithStrategy`

对管控面而言, 将"前置条件检查 + 协作关机超时升级强关"下沉到 VMM 内部执行, 可以消除状态查询与发令之间的 TOCTOU 竞态, 并避免管控组件自身重启导致超时升级丢失.

为保持易于验证的性质, 策略类型不设计为任意组合的动作脚本, 而是直接用类型编码**单调升级流水线**:

```rust
pub struct ShutdownStrategy {
    /// Checked atomically in the decision layer (e.g. RequireOwned vs AnyState).
    pub precondition: ShutdownPrecondition,
    /// Optional stage 1: inject guest shutdown trigger and wait up to `timeout` in Owned::Running.
    pub graceful: Option<GracefulShutdown>,
    /// Stage 2: timeout bound for Vmm::Stopping (`None` waits indefinitely for clean flush).
    pub stopping_timeout: Option<Duration>,
}

pub struct GracefulShutdown {
    pub trigger: GuestShutdownTrigger,
    pub timeout: Duration,
}
```

例如: "仅当 `Owned` 时执行 ACPI 关机, 60s 超时后强制关机, 随后无限等待刷盘完成后退出 VMM", 即对应 `precondition: RequireOwned`, `graceful: Some(AcpiPowerButton, 60s)`, `stopping_timeout: None`.
- 在 Stage 1 倒计时期间, VM 仍处于 `Owned { guest: Running }` ("等待 guest"); 若 Guest 提前完成 S5 关机则立即取消定时器进入 `Stopping`; 若期间收到 `PowerOffVm` 或 `ShutdownVmm` 则直接短路升级进入 `Stopping`.

### 4.4 `Owner::drop` 的边界

`Owner` 的析构只做本地释放, 不承担任何需要成功的工作: 不刷盘, 不复位与其他进程共享的硬件, 不 `unlink` 路径, 不无界阻塞. 这些工作放在离开 `Owned` 时按值消耗机器的显式路径里, 三条路径各不相同:

- **进入 `Stopping`**: 排空 I/O 并刷盘, 收齐执行体后释放.
- **提交移交**: 刷盘在提交点之前完成; 提交后只关闭本地句柄, 绝不触碰已移交的后端.
- **进入 `ErrorHeld`**: 只冻结执行, 不释放任何现场.

这样, 无论 `Owner` 因为哪种原因被析构 (包括 panic 展开), 都不会破坏磁盘或对端的状态.

## 5. 实现状态

截至 2026-12-23, 路径相对 `crates/vmm/src/`:

| 部分 | 状态 | 位置 |
| :--- | :--- | :--- |
| `Configuring`, `Importing`, `Running`, `Pausing`, `Paused`, `Saving`, `Stopping` | 已实现; `Importing` 只用于快照 | `lifecycle/` |
| `SaveSnapshot`, `RestoreVm` | 已实现, 见 `docs/drafts/snapshot.md` | `snapshot/`, `job.rs`, `machine/{run,restore}.rs` |
| 暂停的静止条件 | vCPU 与 Worker 已实现; 内存 retire 还没有使用者, 尚未接入 | `lifecycle/pausing.rs`, `devices/custody.rs` |
| 暂停的时间锚点与停表 | 已实现: guest 的 TSC, kvmclock 与 deadline 定时器看不到暂停的时间, `CLOCK_REALTIME` 因此落后宿主一个暂停时长 | `kvm/clock.rs`, `machine/run.rs` |
| `PauseVm` 的超时, 中止与抢占 | 已实现 | `pause_waiters.rs`, `lifecycle/vmm.rs` |
| `BuildVm`, `StartVm`, `PauseVm`, `ResumeVm`, `PowerOffVm`, `ShutdownVmm` | 已实现 | `lifecycle/vmm.rs` `Vmm::on_request` |
| `PressPowerButton` | 已实现: 一个边沿中断, 由 ACPI-GED 转成对电源键设备的通知, 没有需要保存的设备状态 | `devices/power.rs`, `arch/x86_64/acpi.rs` |
| guest 关机后退出 (S5) | 已实现: ACPI 睡眠控制寄存器 (PIO `0x600`) | `devices/power.rs`, `machine/dispatch.rs` |
| `HandoverState` | 未实现, API 中的定义已注释掉 | `crates/api/src/lib.rs` |
| `ExitFacts`, `AllExited`, 停机超时 | 已实现, 执行体是 vCPU 与设备 Worker; Worker 退出前刷盘, 后端在 `vmm-main` 手里时也交给它刷 | `lifecycle/{facts,stopping}.rs` |
| 设备故障隔离 | 已实现: Worker 在停机之前 panic 只损失该设备, 暂停也照常完成; 线程创建失败则启动失败 | `lifecycle/vmm.rs`, `devices/virtio.rs` |
| guest 复位后退出 | 已实现; 还没有 `RebootPolicy` 配置项 | `lifecycle/facts.rs` |
| `ErrorHeld`, `ResetVm`, `ShutdownWithStrategy` | 未实现 | - |

代码中每个状态是一个类型, 转移按值消耗旧状态, 统一返回 `Step` (效果与后继状态). 代码没有 `Owned` 与 `Guest` 这两层嵌套: `Running`, `Pausing`, `Paused`, `Saving` 直接是 `Vmm` 的变体, 共有的数据放在 `Live` 中. 嵌套在本文中表达的约束 (只有持有机器时才有运行状态) 仍然成立, 因为只有这几个状态类型持有 `Live`.

留到以后的工作:

| 工作 | 时机 | 见 |
| :--- | :--- | :--- |
| 实现中加入内存 retire 与 `Revoke` 命令 (规约已包含) | 第一次需要时 | `docs/specs/lifecycle/README.md` §7 |
