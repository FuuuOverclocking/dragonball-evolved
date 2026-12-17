# VMM 的状态模型设计

> 在无穷维空间中选择了这种设计, 体现了作者什么样的观点呢..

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
    /// Receiving incoming migration or live-upgrade state; does not own execution yet.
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
    /// Executing a machine-wide mutually exclusive transition (e.g. Pausing, Resetting)
    /// that will return to Running or Paused; main loop only accepts a subset of requests.
    Busy(..),
}
```

由于不可逆的停机拆到了顶层 `Vmm::Stopping`, `Guest::Busy` 的职责保持纯粹: 它只表达**完成后仍留在 `Owned` 内的互斥变更**.

```mermaid
stateDiagram-v2
    [*] --> Configuring
    Configuring --> Owned: BuildVm / StartVm
    Configuring --> [*]: ShutdownVmm

    [*] --> Importing
    Importing --> Owned: Takeover committed
    Importing --> [*]: Abort / ShutdownVmm

    state Owned {
        Running --> Busy: Pause / ResetVm
        Paused --> Busy: ResetVm
        Busy --> Paused: Quiesced
        Busy --> Running: Reset done
        Paused --> Running: Resume
    }

    Owned --> [*]: Handover / Migration committed
    Owned --> Stopping: PowerOffVm / ShutdownVmm / Guest exit / Fault
    Owned --> ErrorHeld: Fatal fault (with error_hold)
    Stopping --> [*]: Converged (log ExitFacts)
    Stopping --> ErrorHeld: Teardown fault or timeout (with error_hold)
    ErrorHeld --> [*]: ShutdownVmm
```

## 3. 操作分类

对于运行期的各类操作, 我们统一从四个问题审视: **"在等什么"**, **"超时/中止的含义"**, **"状态中的位置"**, **"Shutdown 时"**.

### 3.1 整机层面互斥级变更

例如: `Pause`, 本地快照生成准备, `ResetVm` (硬复位).

- **在等什么**: 等待 Host 侧受控执行体静止或完成重建, 包括所有 vCPU 线程退出 `KVM_RUN`, 设备工作线程与 `io_uring` 在途 I/O 排空.
- **超时/中止的含义**: Host 侧受控步骤正常应在有界时间内完成, 不支持常规用户取消; 若超时则意味着内核调用卡死或后端死锁, 无法保证状态一致性, 按整机故障处理 (转入 `Stopping` 或按策略进入 `ErrorHeld`).
- **状态中的位置**: 位于 `Vmm::Owned { guest: Guest::Busy(..) }`, 独占整机状态转移, 完成后携带相应 `Proof` (如 `AllParked`) 进入 `Paused` 或 `Running`.
- **Shutdown 时**: 立即中止原变更目标, 向挂起的请求方回复被关机打断的错误, 已发起的停顿等待直接合流升级入 `Vmm::Stopping`.

### 3.2 领域级变更

同一领域内互斥, 不同作用域互不阻塞. 例如: 块设备限流参数更新, 日志更新, 热插设备在 Host 侧的资源分配与 IOMMU/内存槽同步.

- **在等什么**: 仅等待目标子系统或设备后端在 Host 侧完成局部状态变更, 不依赖 Guest 响应, 也不要求整机其他子系统停顿.
- **超时/中止的含义**: 局部故障就地隔离. 失败或超时仅回滚该领域变更并向调用方返回错误, 不中断 Guest 运行 (唯有底层地址空间/IOMMU 映射出现不可恢复的半途不一致时, 才升级为整机故障).
- **状态中的位置**: 保持在 `Guest::Running` 或 `Guest::Paused` 内, 由所属领域的局部状态承载互斥, 不进入整机 `Guest::Busy`.
- **Shutdown 时**: 取消尚未提交的局部变更; 已打开或已绑定的后端资源随整机一并纳入 `Vmm::Stopping` 的排空与落盘集合.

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

## 4. 关闭与复位操作设计

"关闭" 跨越 Guest OS, VM 实例资源 (`Owner`) 与 VMM 宿主进程三层边界, 需要用不同的动词操作显式区分前置条件与资源语义.

### 4.1 操作清单与演进规划

| 阶段 | 操作命名 | 有效状态范围 | 核心语义 |
| :--- | :--- | :--- | :--- |
| 基线 | `PressPowerButton` | 仅 `Vmm::Owned` (`Guest::Running`) | 向 ACPI 注入电源键事件, 请求 Guest OS 优雅关机; 注入即返回, 属于"等待 guest" |
| 基线 | `PowerOffVm` | 仅 `Vmm::Owned` | 虚拟"拔电源线": 踢出所有 vCPU, 排空并 flush 块设备等后端, 进入 `Vmm::Stopping`; 在非 `Owned` 状态下明确拒绝以防管控误操作 |
| 基线 | `ShutdownVmm` | `Vmm` 全部状态 (`SIGINT`/`SIGTERM` 同义) | 关闭当前 VMM 进程: `Configuring`/`Importing` 下清理本地状态直接退出; `Owned` 下进入 `Vmm::Stopping`; `ErrorHeld` 下解除异常冻结并退出 |
| 后续 | `ResetVm` | 仅 `Vmm::Owned` | 硬复位机器: 经 `Guest::Busy(Resetting)` 停住 vCPU 并重置设备与寄存器, 复用已有 `VmFd`/内存/VFIO 映射重新引导, 不进入 `Stopping` |
| 后续 | `ShutdownWithStrategy` | 由前置条件指定 | 托管在 VMM 内的单调升级关机策略 (见 4.3) |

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
