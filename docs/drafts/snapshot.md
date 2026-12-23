# 停机快照 (草案)

> 状态: 已实现 (2026-12-22). §1 的形态已由用户确认, 与最初方案的出入记在 §6.
>
> 前置: `docs/lifecycle.md` (状态与答复规则), `docs/drafts/clock-survey.md` (时钟), `docs/drafts/virtio.md` §2 (`Core` 归还).

目标: 把一台已暂停的 VM 存成一个目录, 之后在同一台宿主上由新的 VMM 进程恢复, guest 觉察不到中断. 不含增量快照, 在线快照, 跨机迁移.

## 1. 对外的形态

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
- `RestoreVm` 只在 `Configuring` 且没有任何编辑时接受, 答复成功时已经是 `Paused`; `resume = true` 时已经是 `Running`. 失败后 VMM 与没有请求过一样, 可以再试.
- `[machine]` 与 `[restore]` 同时出现时, `RestoreVm` 排在所有编辑之后, 因而被拒绝, guest 不会运行.
- 除了磁盘, `serial` 与 `virtio_consoles` 也可以改用别的端点, 写法与 `[machine]` 中相同. 见 `examples/restore.toml`.

### 1.2 宿主资源 (磁盘路径, 控制台端点) 从哪里来

| 方案 | 优点 | 问题 |
| :--- | :--- | :--- |
| **A. 快照记录原来的, 恢复时可按 `id` 覆盖 (采用)** | 恢复只需要一个目录; 不会写错 CPU 数等 guest 可见的配置 | 快照里有宿主路径 |
| B. 恢复时照常写完整的 `[machine]`, 与快照核对 | 宿主资源只有一个来源 | 大部分内容重复, 且必须与快照一致, 写错只能报错 |

快照**不包含磁盘内容**. 保存之后若继续运行原 VM, 它会改写磁盘, 快照就与磁盘不一致了, 恢复后文件系统会损坏. 所以调用者要在暂停期间复制磁盘 (如 `cp --reflink`), 恢复时指向副本. 快照记录每块盘的大小与修改时间, 不一致时拒绝恢复; 指定了 `path` 的盘只核对大小.

路径在保存时变成绝对路径, 因为恢复它的进程可能有别的工作目录.

### 1.3 格式与兼容性

```text
/snapshots/a/
├── memory        # guest RAM, 稀疏文件, 偏移与 memfd 相同
└── state.json    # 其余全部, 最后写入; 有它才算快照完整
```

- `state.json` 带 `version`. **基线不承诺兼容**: 版本不同就拒绝. 承诺兼容等于冻结内部结构, 而多队列, `io_uring` 等还会改变设备状态的划分.
- CPU 型号, 微码或 KVM 不同, 使得宿主支持的 CPUID 与快照中的不同时, 也拒绝. 放宽这一条需要 CPU model, 不在基线内.
- `state.json` 含有 guest 的寄存器, `memory` 是它的全部内存, 所以目录与文件都只有属主可读.

**`state.json` 用 JSON 还是 MessagePack**: 以 2 个 vCPU, 1 块盘的真实快照计算 (MessagePack 一栏按保留字段名, 十六进制串改为二进制估算):

| | JSON | MessagePack | JSON + gzip |
| :--- | :--- | :--- | :--- |
| 大小 | 42 KB | 约 22 KB | 3.5 KB |

- 收益小: 每个 vCPU 约 16 KB, 与以百 MiB 计的 `memory` 相比可以忽略; 保存与恢复的时间几乎都花在内存与 `fsync` 上. 若真要省空间, 压缩的效果也远好于换编码.
- 代价: 多一个依赖 (`rmp-serde`), 且失去 `jq`, 文本 diff, 以及测试中直接改字段来构造损坏快照的便利.
- JSON 的已知问题是大整数: MSR 等 u64 常超过 2^53, 有些工具会丢精度. 实测 `jq` 1.8 原样输出时不丢, 但参与运算会丢.
- **建议保留 JSON**. 编码只出现在 `snapshot/{save,load}.rs` 两处, 二进制数据统一由 `primitive::Blob` 与 `kvm::Raw` 表示, 以后要换也是局部改动. 迁移时要在网络上传输状态, 届时再比较一次.

## 2. 已知的语义与限制

- **时间冻结**: 与暂停一样, guest 的时钟从保存时的读数继续走, `CLOCK_REALTIME` 因此落后宿主, 需要 guest 自己对时 (NTP). 以后可增加 `AdvanceRealtime` 选项 (`clock-survey.md` §5).
- **同一个快照可以恢复多次**, 但每次恢复出的随机数状态, 主机名等都相同. 需要 VMGenID 才能告知 guest, 不在基线内 (`docs/scope.md` §7).
- **嵌套虚拟化**: guest 开启了 VMX 或 SVM 时拒绝保存 (`unsupported`), 因为没有保存 L2 的状态.

## 3. 保存

```mermaid
stateDiagram-v2
    Paused --> Saving: SaveSnapshot
    Saving --> Paused: 写完或失败
    Saving --> Stopping: ShutdownVmm / 信号 / 故障
```

`Saving` 是一种 `Busy`, 因为要等 vCPU 线程和写文件. 期间 `ResumeVm`, `PowerOffVm` 答复 `busy`, `PauseVm` 直接成功, 因为 VM 一直是停着的.

1. **收集**: vCPU 的 fd 归各自的线程, 所以由它们读取自己的状态并上报. `vmm-main` 不等待, 与等待停靠的方式相同. 请求放在 `RunTarget` 旁边, 取走一次即消失, 目标仍是原来的 `Park(epoch)`, 所以停靠的协议与不变量都没有改变. 收齐后, `vmm-main` 同步读取 VM 级状态和设备状态; 暂停期间 `Core` 都在它手里.
2. **写入**: 交给一个后台线程. 实测 1 GiB 全部写满时写入 0.24 s, 加 `fsync` 共 0.5 s, 远超主循环 10 ms 的上限. 线程拿 memfd 的副本, 用 `SEEK_DATA` 跳过从未写过的页; 空闲的 1 GiB guest 只占 59 MiB.
3. **顺序**: 磁盘 `fdatasync` -> `memory` 写入并 `fsync` -> `state.json` 写成临时文件, `fsync`, 改名 -> `fsync` 目录. 中途失败或被抢占只会留下没有 `state.json` 的目录. 目录中已有 `state.json` 时拒绝, 不覆盖. 写入期间对目录加 `flock`, 防止两个 VMM 写到一起.
4. **停机抢占**: 置一个取消标志, 线程每写一块检查一次. 它只读 memfd 的副本, 不经过 guest 内存的映射, 所以 `AllExited` 不必等它.

相对 LC §4.1 的简化: 不设 `Paused<Live>` / `Paused<Frozen>`, 也不缓存. 暂停期间状态不变, 再次保存时重新读取即可.

### 3.1 保存什么

| 部分 | 内容 |
| :--- | :--- |
| 规格 | vCPU 数, 内存大小, 设备及其 `id`, 宿主路径与端点 |
| 分配记录 | `MemoryMap`, 设备的位置 (`FunctionPath`). 恢复时核对, 不一致则拒绝 |
| VM | kvmclock (`FrozenClock`), PIT, 两个 PIC, IOAPIC |
| vCPU | `MP_STATE`, `REGS`, `SREGS`, `XSAVE2`, `XCRS`, `DEBUGREGS`, `LAPIC`, `CPUID2`, `MSRS`, `VCPU_EVENTS`, TSC 与停靠时收回的 deadline |
| PCI | 配置空间, MSI-X 表, 已触发但被屏蔽的向量 |
| virtio | 寄存器, 阶段, 每个队列的游标; 控制台已读入但 guest 还没取走的输入, 以及打印到一半的描述符链 |
| 串口 | `vm-superio` 的 `SerialState` |
| 派生值 (不保存) | GSI 的分配与路由, irqfd, ioeventfd, 解码后的 BAR, memslot |
| 有意略去的 MSR | kvmclock 的墙钟: 写入会让 KVM 立即改写 guest 内存, 而 Linux 每次读取前都会自己写一次. Hyper-V 的 MSR: 没有向 guest 提供 |

MSI-X 的 GSI 对 guest 不可见, 所以不属于必须重放的分配: 新进程按自己的次序分配即可.

读取顺序沿用原来的结论: 每个 vCPU 先读 `MP_STATE`, 因为它会促使内核处理待决的 INIT/SIPI.

## 4. 恢复

1. 在后台线程读取并校验 `state.json`, 建 memfd, 读入 `memory`. 实测 1 GiB 写满时 0.4-0.5 s. 期间处于 `Importing`, 可被 `ShutdownVmm` 中止.
2. `vmm-main` 建机: 与 `build_machine` 共用内存, memslot, irqchip, vCPU 的创建, 只是不加载内核, 改为写入状态.
3. vCPU: 先全部创建, 再逐个写入: `CPUID2` -> `REGS` -> `SREGS` -> `MP_STATE` -> `XSAVE` -> `XCRS` -> `DEBUGREGS` -> `LAPIC` -> `MSRS` -> TSC -> `VCPU_EVENTS`. 最后一项放在最后, 因为写寄存器会丢掉待注入的异常.
4. VM: PIC / IOAPIC. kvmclock 与 PIT 由第一次 `ResumeVm` 启动.
5. 设备: 重建 PCI 总线与设备, 由它们推导路由和 doorbell; 有待处理的中断则重新触发.
6. 启动线程, 初始目标是 `Park`, 经一轮普通的暂停进入 `Paused`. deadline 与 TSC 的其余部分由 `ResumeVm` 走与普通暂停相同的路径. `resume = true` 时直接下发 `Run`, 跳过这一轮暂停.

第 2 至 6 步在 `vmm-main` 上同步执行, 2 个 vCPU 时实测约 3 ms, 与冷启动的建机同类 (`docs/lifecycle.md` §2.2).

**内存为什么复制而不是映射快照文件**: `MAP_PRIVATE` 映射文件能立刻恢复, 按需读入, 但 guest 内存就不再是可共享的 memfd (`docs/drafts/memory.md` M0 Q3), 且文件在 VM 存续期间不能改动. 基线先复制; 需要秒级以下恢复大内存时, 再考虑 `userfaultfd`.

## 5. 验证

- **往返一致**: 保存, 恢复, 不运行再保存, 两份 `state.json` 除宿主路径与磁盘的修改时间外相同, `memory` 逐字节相同. 唯一的例外是 guest 没有使用的段寄存器的类型位, KVM 写回时会改变它们.
- **真实负载**: guest 正在校验磁盘读写时保存, 杀掉 VMM, 在新进程恢复, 校验必须继续到结束; 时钟的最大一步不超过暂停测试的界限; 两个 vCPU 都要继续工作.
- **损坏的输入**: 截断的文件, 错误的版本, 不同的 CPUID, 大小不符的磁盘, 都必须报错而不是启动. `state.json` 是不可信输入, 反序列化时重新检查各类型的不变量.
- **状态机**: `Saving` 与 `Importing` 加入 `lifecycle/exhaustive_tests.rs`.

覆盖以上各项的测试在 `tests/vmm_lifecycle.rs` (真实 guest) 与 `lifecycle/exhaustive_tests.rs` (事件的所有交错; 只有保存, 恢复由 `lifecycle/tests.rs` 逐项检查). 停靠协议没有改变, 所以 `docs/specs/lifecycle/` 没有加入快照.

## 6. 与最初方案的出入

- `BuildVm` 顺带实现, 与恢复共用同一条路径 (`docs/lifecycle.md` §2.2). 从未运行的 VM 也可以保存, 恢复后从头引导.
- 不保存 GSI 账本, 理由见 §3.1.
- 后台线程用 `docs/drafts/threading.md` §5 的方案 B.

## 7. 以后: 检查点树与增量快照

现在的格式与它们不冲突, 要改的是以下几处:

- **空洞的含义**: 现在 `memory` 的空洞表示全零. 增量快照需要区分 "全零" 与 "与父节点相同", 所以必须另外记录有哪些页, 不能再依赖稀疏文件.
- **`state.json` 仍可每次写完整的一份**: 它很小, 不需要增量, 只要加上指向父节点的引用.
- **磁盘**: 修改时间只能认出 "保存之后没再动过" 的盘. 回到较早的检查点时盘早已改变, 所以每个节点都要有自己的磁盘快照 (reflink 副本或 qcow2 层).
- **脏页**: 需要 dirty log, 以及设备 Worker 写入 guest 内存时的标脏.

## 8. 以后: memfd 以外的内存

guest 内存的映射日后会有不同选项, 后备也不再只有 memfd, 例如 hugetlb, 匿名内存, 按需读入的快照文件 (`MAP_PRIVATE`), DAX / `virtio-pmem` 的文件, 以及机密计算的 `guest_memfd`. 基线只有一个 sealed memfd, 现在的实现在以下几处依赖这一点:

| 现在的假设 | 换成其他形式时 |
| :--- | :--- |
| 所有 RAM 都在同一个后备 (`GUEST_RAM_BACKING`) 中, 恢复时不符就拒绝 | 可能有多个后备, 种类也可能不同 |
| `memory` 的偏移就是 memfd 的偏移 | 偏移应由快照自己定义, 并记录它与内存区域的对应关系, 不随后备改变 |
| 保存时只读 memfd 的副本, 不经过映射, 所以 `AllExited` 不必等保存线程 | 匿名内存与 `MAP_PRIVATE` 没有能读到 guest 当前内容的 fd, 只能经过映射读取. 保存线程就成了 guest 内存的使用者, 必须在它退出后才能 `munmap` (C8) |
| 用 `SEEK_DATA` 找出写过的页 | 不是每种后备都支持, 粒度也可能是大页; 需要各自的办法, 或退化为扫描全零页 |
| VMM 能读到全部内存 | `guest_memfd` 的私有内存读不到, 需要机密计算自己的导出机制 |
| 后备的种类与页大小随 `MemoryMap` 存入快照, 恢复时照旧 | 见下 |

**要区分的两件事**: 内存区域的 GPA 与大小对 guest 可见, 恢复时必须原样重放; 用什么后备, 怎样映射, 则是宿主资源, 应当像磁盘路径一样允许恢复时另选 (§1.2). 例如用 memfd 保存, 恢复时改用 hugetlb, 或直接映射快照文件. 现在的 `MemoryMap` 把二者记在一起, 引入第二种后备时需要拆开.

文件后备 (DAX / `virtio-pmem`) 又不同: 它的内容本来就在宿主文件里, 更接近磁盘, 应当按磁盘的规则处理, 不复制进 `memory`.
