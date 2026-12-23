# 停机快照 (草案)

> 状态: 设计草案 (2026-12-22), 尚未实现. §1 是需要用户决定的部分, 其余是实现方案.
>
> 前置: `docs/lifecycle.md` (状态与答复规则), `docs/drafts/clock-survey.md` (时钟), `docs/drafts/virtio.md` §2 (`Core` 归还).

目标: 把一台已暂停的 VM 存成一个目录, 之后在同一台宿主上由新的 VMM 进程恢复, guest 觉察不到中断. 不含增量快照, 在线快照, 跨机迁移.

## 1. 待决定

### 1.1 API 与配置的形态

```text
POST /v1/save-snapshot      { "dir": "/snapshots/a" }
POST /v1/restore-vm         { "dir": "/snapshots/a", "disks": [{ "id": "rootfs", "path": "/copy.ext4" }] }
```

```toml
[dragonball]
api_sock = "/tmp/a/api.sock"

[restore]                       # 代替 [machine], 二者只能有一个
dir = "/snapshots/a"
resume = true                   # 默认 false: 停在 Paused

[[restore.disks]]               # 可选: 这块盘改用别的文件
id = "rootfs"
path = "/copy.ext4"
```

- `SaveSnapshot` 只在 `Paused` 时接受, 答复成功时快照已经完整落盘, VM 仍然是 `Paused`. 不自动暂停: 调用者往往要在暂停期间同时复制磁盘.
- `RestoreVm` 只在 `Configuring` 且没有任何编辑时接受, 答复成功时已经是 `Paused`.
- **建议**: 按上面的形态.

### 1.2 宿主资源 (磁盘路径, 控制台端点) 从哪里来

| 方案 | 优点 | 问题 |
| :--- | :--- | :--- |
| **A. 快照记录原来的, 恢复时可按 `id` 覆盖 (建议)** | 恢复只需要一个目录; 不会写错 CPU 数等 guest 可见的配置 | 快照里有宿主路径 |
| B. 恢复时照常写完整的 `[machine]`, 与快照核对 | 宿主资源只有一个来源 | 大部分内容重复, 且必须与快照一致, 写错只能报错 |

快照**不包含磁盘内容**. 保存之后若继续运行原 VM, 它会改写磁盘, 快照就与磁盘不一致了, 恢复后文件系统会损坏. 所以调用者要在暂停期间复制磁盘 (如 `cp --reflink`), 恢复时指向副本. 快照记录每块盘的大小与修改时间, 不一致时拒绝恢复; 指定了 `path` 的盘只核对大小.

### 1.3 格式与兼容性

```text
/snapshots/a/
├── memory        # guest RAM, 稀疏文件, 偏移与 memfd 相同
└── state.json    # 其余全部, 最后写入; 有它才算快照完整
```

- `state.json` 带 `version`. **建议基线不承诺兼容**: 版本不同就拒绝. 承诺兼容等于冻结内部结构, 而多队列, `io_uring` 等还会改变设备状态的划分.
- CPU 型号, 微码或 KVM 不同, 使得宿主支持的 CPUID 与快照中的不同时, 也拒绝. 放宽这一条需要 CPU model, 不在基线内.
- JSON 便于检查与测试; 每个 vCPU 约十几 KB, 大小不是问题.

## 2. 已知的语义

- **时间冻结**: 与暂停一样, guest 的时钟从保存时的读数继续走, `CLOCK_REALTIME` 因此落后宿主, 需要 guest 自己对时 (NTP). 以后可增加 `AdvanceRealtime` 选项 (`clock-survey.md` §5).
- **同一个快照可以恢复多次**, 但每次恢复出的随机数状态, 主机名等都相同. 需要 VMGenID 才能告知 guest, 不在基线内 (`docs/scope.md` §7).

## 3. 保存

```mermaid
stateDiagram-v2
    Paused --> Saving: SaveSnapshot
    Saving --> Paused: 写完或失败
    Saving --> Stopping: ShutdownVmm / 信号 / 故障
```

`Saving` 是一种 `Busy`, 因为要等 vCPU 线程和写文件. 期间 `ResumeVm`, `PowerOffVm` 答复 `busy`.

1. **收集**: vCPU 的 fd 归各自的线程, 所以由它们读取自己的状态并上报. `vmm-main` 不等待, 与等待停靠的方式相同. 收齐后, `vmm-main` 同步读取 VM 级状态和设备状态; 暂停期间 `Core` 都在它手里.
2. **写入**: 交给一个后台线程. 实测 1 GiB 全部写满时写入 0.24 s, 加 `fsync` 共 0.5 s, 远超主循环 10 ms 的上限. 线程拿 memfd 的副本, 用 `SEEK_DATA` 跳过从未写过的页; 空闲的 1 GiB guest 只占 59 MiB.
3. **顺序**: 磁盘 `fdatasync` -> `memory` 写入并 `fsync` -> `state.json` 写成临时文件, `fsync`, 改名 -> `fsync` 目录. 中途失败或被抢占只会留下没有 `state.json` 的目录. 目录中已有 `state.json` 时拒绝, 不覆盖.
4. **停机抢占**: 置一个取消标志, 线程每写一块检查一次. 它只读 memfd 的副本, 不经过 guest 内存的映射, 所以 `AllExited` 不必等它.

相对 LC §4.1 的简化: 不设 `Paused<Live>` / `Paused<Frozen>`, 也不缓存. 暂停期间状态不变, 再次保存时重新读取即可.

### 3.1 保存什么

| 部分 | 内容 |
| :--- | :--- |
| 规格 | vCPU 数, 内存大小, 设备及其 `id`, 宿主路径与端点 |
| 分配记录 | `MemoryMap`, PCI 拓扑 (`FunctionPath`), GSI 账本. 恢复时重放, 不重算 |
| VM | kvmclock (`FrozenClock`), PIT, 两个 PIC, IOAPIC |
| vCPU | `MP_STATE`, `REGS`, `SREGS`, `XSAVE2`, `XCRS`, `DEBUGREGS`, `LAPIC`, `CPUID2`, `MSRS`, `VCPU_EVENTS`, TSC 与停靠时收回的 deadline |
| PCI | 配置空间, MSI-X 表, 已触发但被屏蔽的向量 |
| virtio | 寄存器, 阶段, 每个队列的游标; 控制台已读入但 guest 还没取走的输入, 以及打印到一半的描述符链 |
| 串口 | `vm-superio` 的 `SerialState` |
| 派生值 (不保存) | GSI 路由, irqfd, ioeventfd, 解码后的 BAR, memslot |

读取顺序沿用原来的结论: 每个 vCPU 先读 `MP_STATE`, 因为它会促使内核处理待决的 INIT/SIPI.

## 4. 恢复

1. 在后台线程读取并校验 `state.json`, 建 memfd, 读入 `memory`. 实测 1 GiB 写满时 0.4-0.5 s. 期间处于 `Importing`, 可被 `ShutdownVmm` 中止.
2. `vmm-main` 建机: 与 `build_machine` 共用内存, memslot, irqchip, vCPU 的创建, 只是不加载内核, 改为写入状态.
3. vCPU: `CPUID2` -> `SREGS` / `REGS` -> `XCRS` / `XSAVE` -> `DEBUGREGS` -> `LAPIC` -> `MSRS` (含 TSC, 不含 deadline 与 kvmclock 的墙钟) -> `VCPU_EVENTS` -> `MP_STATE`.
4. VM: 各 vCPU 的 TSC 偏移对齐 -> `KVM_SET_CLOCK` -> 墙钟 MSR -> PIT -> PIC / IOAPIC.
5. 设备: 重建 PCI 总线与设备, 由它们推导路由和 doorbell; 有待处理的中断则重新触发.
6. 启动线程, 初始目标是 `Park`, 进入 `Paused`. deadline 与 TSC 的其余部分由 `ResumeVm` 走与普通暂停相同的路径.

第 6 步也使 `BuildVm` (构建但不运行) 可以顺带实现.

**内存为什么复制而不是映射快照文件**: `MAP_PRIVATE` 映射文件能立刻恢复, 按需读入, 但 guest 内存就不再是可共享的 memfd (`docs/drafts/memory.md` M0 Q3), 且文件在 VM 存续期间不能改动. 基线先复制; 需要秒级以下恢复大内存时, 再考虑 `userfaultfd`.

## 5. 验证

- **往返一致**: 保存, 恢复, 不运行再保存, 两份 `state.json` 除宿主路径外相同, `memory` 逐字节相同.
- **真实负载**: guest 正在校验磁盘读写时保存, 杀掉 VMM, 在新进程恢复, 校验必须继续到结束; 时钟的最大一步不超过暂停测试的界限; 两个 vCPU 都要继续工作.
- **损坏的输入**: 截断的文件, 错误的版本, 不同的 CPUID, 大小不符的磁盘, 都必须报错而不是启动. `state.json` 是不可信输入, 反序列化时重新检查各类型的不变量.
- **状态机**: `Saving` 与 `Importing` 加入 `lifecycle/exhaustive_tests.rs`.

## 6. 步骤

1. vCPU 与 VM 的 KVM 状态: 读取, 写入, 进程内的往返测试.
2. 设备状态: `pci`, `virtio`, 串口; 队列游标与控制台缓冲.
3. 保存: `Saving`, 后台线程, `SaveSnapshot`.
4. 恢复: `Importing`, `RestoreVm`, 配置段, 端到端测试; 顺带 `BuildVm`.

后台线程用 `docs/drafts/threading.md` §5 的方案 B (每个任务一个 `std` 线程): 方案 A 依赖 tokio 运行时, 而它将被替换; 方案 C 等到安装 seccomp 时再说.
