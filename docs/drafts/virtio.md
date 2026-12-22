# Virtio: 传输层与设备生命周期 (草案)

> 状态: 草案. 拆分自原 `docs/drafts/crates.md` (切面 3), 参考 Virtio 1.4 规范与 QEMU, Cloud Hypervisor, Firecracker 源码. §1-§3 已实现, 停靠除外.
>
> 前置: `threading.md`; 门铃 ioeventfd 与 MSI-X 路由见 `pci.md`; 暂停时的 Worker 停靠见 `snapshot.md`.

## 1. 传输层 (已实现, 2026-12-21)

```text
crates/virtio/src/
├── bar.rs         # BAR 布局, vendor capability, 地址解码
├── transport.rs   # Transport: 寄存器与状态机, 写操作返回 Effect
└── queue.rs       # QueueConfig: 校验过的队列布局 -> virtio_queue::Queue
crates/memory/src/short_view.rs   # ShortView: 供 virtio-queue 使用的 vm_memory::GuestMemory
```

- `Transport` 是纯状态. `write` 返回 `Option<Effect>`: `Activate` (带齐特性, 队列与向量), `Reset`, `Notify`, `ConfigChanged` (设备故障时通知驱动).
- **激活后寄存器冻结**, 直到复位完成. Worker 使用的配置就是 `Activation` 中的那一份, 不会与寄存器不一致.
- **复位期间 `device_status` 保持非 0**, 直到外壳调用 `finish_reset()`. 性质测试证明: 任意写序列下, `Activate` 只在空闲时出现, `Reset` 只在运行时出现.
- 队列布局不合法 (大小, 对齐, 回绕) 时不激活, 置 `DEVICE_NEEDS_RESET`.
- **一个 32 位 BAR**, 32 KiB: 公共配置, ISR, 设备配置, 门铃, MSI-X 表, PBA 各占独立的页. 门铃每队列 4 字节. 原计划用 64 位 BAR, 但窗口在 4 GiB 以下, 64 位没有好处.
- **没有实现 `VIRTIO_PCI_CAP_PCI_CFG`** (规范 4.1.4.9 要求提供). 它让不能映射 BAR 的固件通过配置空间访问设备; 我们没有固件, Linux 也不使用它. 需要引导固件时再补.
- `DirtySlice` 使 `virtio-queue` 写 used 环时也标脏.

## 2. 设备与 Worker (已实现, 2026-12-22)

```text
crates/virtio/src/
├── device.rs      # Backend 与 Core: 各种设备的枚举, Worker 只认识它们
├── queue.rs       # DeviceQueue: 取描述符链, 归还并发中断
├── chain.rs       # 把描述符链拆成可读与可写的缓冲区
├── block.rs       # BlockBackend: 打开的磁盘; BlockCore: 后端 + 队列 + 内存视图
├── console.rs     # ConsoleBackend: 宿主的输入与输出; ConsoleCore
└── file_io.rs     # preadv64 / pwritev64, 处理短传输
crates/vmm/src/
├── devices/virtio.rs  # vmm-main 一侧: 寄存器, 以及后端在谁手里
└── worker.rs          # 每个设备一个线程
```

后端 (磁盘文件, 或控制台的输入与输出) 任一时刻只有一个所有者:

| `BackendOwner` | 含义 | 离开的条件 |
| :--- | :--- | :--- |
| `Here(Backend)` | 没有启用, 或已复位 | 驱动写 `DRIVER_OK`, 组成 `Core` 交给 Worker |
| `WithWorker` | Worker 正在服务, 或因驱动违规而停下 | 复位后 Worker 归还 |
| `Lost` | Worker 已退出, 后端随之丢失 | 不再离开; 可以复位, 但再次启用会失败 |

- `Core` 是访问 guest 内存与发中断的全部权限. Worker 收到它之前和归还之后, 手上没有能接触 guest 的东西.
- 队列游标只在 `Core` 里, 不复制. 复位时丢弃, 只归还后端.
- 磁盘提供的特性: `SEG_MAX`, `FLUSH`, `EVENT_IDX`, 只读磁盘加 `RO`. 控制台只有 `EVENT_IDX`, 即一个端口, 收发各一个队列. 都不提供间接描述符.
- Worker 反复调用 `Core::serve_next`, 每次之后查看一次命令. 对磁盘, 一次是一个请求; 对控制台, 一次最多 64 KiB 输出加 4 KiB 输入, 所以大量输出不会耽误输入 (输出刷屏时 Ctrl-C 实测 25 ms 生效).
- 没有事做时, Worker 在 `poll` 中同时等门铃, 命令与 `Core::input()`. **等待输入因此总能被命令打断**, 步骤 6 的停靠可以直接利用.
- 控制台最多预读一批输入 (4 KiB). guest 取走之前不再读, 由宿主的管道或终端形成反压. 预读的输入属于后端, 复位后仍在.
- 退出前 flush.

故障的影响范围:

| 情况 | 结果 |
| :--- | :--- |
| 请求本身无意义 (越界, 类型未知), 或宿主 I/O 出错 | 只有该请求失败 |
| 描述符链违规 | 设备停下并置 `DEVICE_NEEDS_RESET`, 复位后可再用 |
| 控制台的输入结束或出错 | 不再有输入, 输出照常 |
| Worker panic | 该设备永久故障, VM 继续运行 |

Linux 不处理 `DEVICE_NEEDS_RESET`, 所以后两种情况下 guest 会看到 I/O 一直不返回.

## 3. 激活与复位的流程

- **写 `DRIVER_OK`**: `Transport::write` 返回 `Activate` -> `vmm-main` 组成 `Core`, 发给 Worker, 应答 vCPU. 组成失败时后端留在 `vmm-main`, 置 `DEVICE_NEEDS_RESET`.
- **写 0 (复位)**: 返回 `Reset`, 寄存器中的状态保持非 0 -> `vmm-main` 向 Worker 发 `Reset` 并立即应答 vCPU -> Worker 做完手上的请求后归还后端 -> `vmm-main` 调用 `finish_reset()`, 驱动才读到 0.
- Worker 已经不在时, `vmm-main` 自己完成复位, 驱动不会一直等待.

关键不变量:

- vCPU 的 MMIO 路径不创建线程, 不 `join`, 也不等待 Worker. Cloud Hypervisor 中 `Barrier` 与 `Vm::pause` 的死锁因此不可能出现.
- `vmm-main` 只在上一次启用的后端已归还之后, 才会再次启用设备.
- 暂停与复位可以任意重叠, 它们向 Worker 要回 `Core` 用同一个命令 (`docs/specs/lifecycle/README.md` §2 "Worker 部分"). 这部分实现之前, 带 virtio 设备的 VM 对 `PauseVm` 答复 `unsupported`.
