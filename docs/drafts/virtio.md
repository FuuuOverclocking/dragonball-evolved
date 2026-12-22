# Virtio: 传输层与设备生命周期 (草案)

> 状态: 草案. 拆分自原 `docs/drafts/crates.md` (切面 3), 参考 Virtio 1.4 规范与 QEMU, Cloud Hypervisor, Firecracker 源码. §1 已实现, §2-§3 未经原型验证.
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

- `Transport` 是纯状态. `write` 返回 `Option<Effect>`: `Activate` (带齐特性, 队列与向量), `Reset`, `Notify`.
- **激活后寄存器冻结**, 直到复位完成. Worker 使用的配置就是 `Activation` 中的那一份, 不会与寄存器不一致.
- **复位期间 `device_status` 保持非 0**, 直到外壳调用 `finish_reset()`. 性质测试证明: 任意写序列下, `Activate` 只在空闲时出现, `Reset` 只在运行时出现.
- 队列布局不合法 (大小, 对齐, 回绕) 时不激活, 置 `DEVICE_NEEDS_RESET`.
- **一个 32 位 BAR**, 32 KiB: 公共配置, ISR, 设备配置, 门铃, MSI-X 表, PBA 各占独立的页. 门铃每队列 4 字节. 原计划用 64 位 BAR, 但窗口在 4 GiB 以下, 64 位没有好处.
- **没有实现 `VIRTIO_PCI_CAP_PCI_CFG`** (规范 4.1.4.9 要求提供). 它让不能映射 BAR 的固件通过配置空间访问设备; 我们没有固件, Linux 也不使用它. 需要引导固件时再补.
- `DirtySlice` 使 `virtio-queue` 写 used 环时也标脏.

## 2. 设备生命周期 Typestate

控制态 `Inactive(Core)`, 运行态 `Running(WorkerHandle)`, 异步复位态 `Resetting(ResetHandle)` 显式分离. 队列游标与后端句柄唯一归属当前状态变体, 不 `clone_queue`.

```rust
/// Explicit ownership partition between control plane and active worker thread.
pub enum DeviceLifecycle<Core, Running, Resetting> {
    /// Control plane owns the full serializable core (including queue cursors).
    Inactive(Core),
    /// Worker exclusively owns runtime queues and I/O engine; control plane holds handle.
    Running(Running),
    /// Async PCI reset in flight; worker will drain I/O and return Core via channel.
    Resetting(Resetting),
}
```

## 3. `DRIVER_OK` 激活与 `DEVICE_RESET` 异步所有权移交

数据流:
- 写 `DRIVER_OK`: `VirtioPciTransport::write_bar -> VirtioLifecycleEffect::Activate -> vmm-main (不受 vCPU seccomp 限制) 将 Core 移交给 Worker 并注册 ioeventfd/irqfd`.
- 写 `0` (`DEVICE_RESET`): `VirtioPciTransport::write_bar` 推入 `Resetting` (对外 `read_bar` 维持非 0 `device_status`) -> 返回 `BeginReset` -> `vmm-main` 注销 `ioeventfd` / 向 Worker 发异步停机信号并**立刻回复 vCPU** -> Worker 排空 `io_uring` 并通过通道按值归还 `Core` -> `vmm-main` 重置 `Core` 并调用 `transport.finish_reset()` 将 `device_status` 置 0.

```rust
// crates/virtio
pub enum VirtioLifecycleEffect {
    Activate {
        acked_features: u64,
        queues: Vec<QueueConfig>,
    },
    /// Transport entered `Resetting` (status stays non-zero until `finish_reset()`).
    BeginReset,
}

pub struct VirtioMmioEffect {
    pub lifecycle: Option<VirtioLifecycleEffect>,
    pub notify_queue: Option<QueueIndex>,
    pub queue_vector_changed: Option<(QueueIndex, MsiVector)>,
    pub config_vector_changed: Option<MsiVector>,
}
```

关键不变量:
- vCPU MMIO 路径绝不 `spawn`, 绝不 `join()`, 绝不 `Barrier::wait()`, 消除 Cloud Hypervisor 的 `Barrier` vs `Vm::pause` AB-BA 死锁及 vCPU 持锁阻塞慢磁盘问题.
- 所有 `Queue` 游标唯一归属 `Inactive(Core)` 或 Worker, 消除 `clone_queue` 与从 guest RAM 倒推 `used_idx`.
- 若在 `Resetting` 期间到来 `Pause` 请求, `vmm-main` 直接等待该异步复位归还 `Core` 合流收敛, 不产生竞态.
