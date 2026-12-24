# 线程模型: 快慢路径与单线程控制面 (草案)

> 状态: 草案. 拆分自原 `docs/drafts/crates.md` (Gemini 辅助调研, 参考 Linux KVM ABI 与 QEMU, Cloud Hypervisor, Firecracker 源码), 结论未经原型验证.
>
> 相关: `pci.md`, `virtio.md`, `memory.md`, `snapshot.md`, `console.md`.

## 1. 问题: 为什么传统 Rust VMM 退化为 `Arc<Mutex<dyn ...>>`

对五个跨层切面 (BAR 重编址, MSI-X 路由, virtio 激活/复位, 动态内存, 暂停快照) 的调研揭示了共同根源: **把 "guest 触发的纯状态变更" 与 "需要跨层或 VM 全局一致的外部副作用" 绑死在同一次 vCPU 同步调用栈中**, 导致所有权倒置 (Ownership Inversion). 设备为了在 vCPU 线程里直接完成 ioctl, 不得不持有 `VmFd` 或回调 trait, 进而整个设备被包进 `Arc<Mutex<dyn BusDevice>>`.

## 2. 三条原则

### 2.1 快慢路径物理分离

- **快路径 (零锁, 绕开 `vmm-main`)**: guest RAM 走 KVM EPT/NPT; virtio 门铃走 `KVM_IOEVENTFD` (`len=0`, `KVM_FAST_MMIO_BUS`) 直达独立设备 Worker; Worker 无锁读取不可变 `GuestMemorySnapshot`, 完成后无锁直写裸 `EventFd` (`KVM_IRQFD`) 注入内核 LAPIC.
- **慢路径 (单线程独占 `&mut Machine`)**: PCI ECAM, virtio BAR 控制寄存器, MSI-X Table/PBA, ACPI PM1, `ttyS0` PIO 等低频 `KVM_EXIT_IO/MMIO`, 由 vCPU 线程通过通道提交 `VcpuSlowExit` 给 `vmm-main` 本地事件循环顺序处理并回传结果.
- `Machine` 整个控制面状态树归 `vmm-main` 单线程独占, 消除 `Arc<Mutex<dyn BusDevice>>`, `Arc<Mutex<MsixConfig>>`, `Arc<Mutex<PciBus>>` 与 `Arc<Mutex<MemoryManager>>`.
- 慢路径通过具体枚举分发 (`PciEcam`, `PciBar`, `AcpiPm`, `Serial`), 不使用 trait object 总线.

### 2.2 协议/设备层向上返回纯效果 (Effect) 与 Diff

- 配置写入, MSI-X 表修改, 内存规划增删与 virtio 状态转换均返回纯数据 `Effect` / `Diff`, 由 `vmm` 外壳在统一事务中对全 VM 视图做投影差分并下发 KVM ioctl.
- 这是 `docs/crates.md` 中 "只有 `vmm` 依赖 `kvm-ioctls`" 规则的设计依据.

### 2.3 Typestate 与能力句柄表达生命周期与独占权

- virtio 设备的 `Inactive` / `Running` / `Resetting` 分离, 见 `virtio.md`.
- `Busy(Pausing) -> Paused` 两阶段收敛, 见 `lifecycle-concurrency.md` §4.1.
- 宿主 stdio 最多归一个设备, 由 `MachineSpec` 检查, 见 `console.md` §1.

## 3. 不变量

- 跨 crate 控制面签名中不出现 `Arc<Mutex<dyn ...>>`.
- vCPU 慢路径不 `spawn`, 不 `join()`, 不 `Barrier::wait()` (理由见 `virtio.md` 3).
- 进入 `Paused` 时 vCPU 与设备 Worker 停靠 (`AllParked`), Worker 将队列游标等运行态按值归还控制态; `Paused` 下的 `Machine` 是无锁的具体数据树, 可直接读取做快照.

## 4. 模块落点

```text
crates/vmm/src/
├── lib.rs              # start() 与单线程本地事件循环 vmm_main
├── machine/            # Machine 组装 (vmm-main 单线程独占)
│   ├── machine.rs      # Machine, QuiescedMachine, 跨切面事务协调方法
│   └── dispatch.rs     # VcpuSlowExit 具体枚举分发 (PciEcam, PciBar, AcpiPm, Serial)
└── vcpu/               # vCPU 线程生命周期, 慢路径转发, immediate_exit 收敛协议
```

## 5. 后台任务的执行方式

`vmm-main` 上只同步执行耗时有界的宿主操作 (判据见 `docs/lifecycle.md` §2.2). 不满足判据的操作交给后台任务. 考虑过三种方案, 接口相同: 提交任务, 结果作为输入回到 `vmm-main` 的循环.

| 方案 | 优点 | 问题 |
| :--- | :--- | :--- |
| A. tokio `spawn_blocking` | 不需要新代码; 任务 panic 变成 `JoinError`, 不会带走 `vmm-main` | 运行时析构会无限等待未完成的阻塞任务, 须手动构建运行时并以 `shutdown_background` 结束; 线程按需创建, 与将来禁止 `clone` 的 seccomp 规则冲突 |
| B. 每个任务一个 `std` 线程, 用 oneshot 回传结果 | 线程名可控; 进程退出时直接回收 | 要自己处理 panic 与结果回传; seccomp 问题同 A |
| C. 启动时创建的专用 spawner 线程 | 线程在安装 seccomp 之前创建, 两者兼容 | 代码最多; 任务串行 |

**采用 B** (2026-12-22, 随快照实现, `crates/vmm/src/task.rs`): A 依赖以后要替换的 tokio 运行时; B 的 panic 与结果回传由 oneshot 一并解决, 发送端被丢弃就说明任务 panic 了. 丢弃 `Task` 只置取消标志, 不等待线程. seccomp 也不需要 C: `vmm-main` 的规则允许创建线程 (`docs/drafts/seccomp.md` Q1). 读取内核镜像也可以改为这样的任务, 与 KVM 初始化同时进行.
