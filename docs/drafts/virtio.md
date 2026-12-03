# Virtio: 传输层与设备生命周期 (草案)

> 状态: 草案. 拆分自原 `docs/drafts/crates.md` (切面 3), 参考 Virtio 1.4 规范与 QEMU, Cloud Hypervisor, Firecracker 源码, 结论未经原型验证.
>
> 前置: `threading.md`; 门铃 ioeventfd 与 MSI-X 路由见 `pci.md`; 暂停时的 Worker 停靠见 `snapshot.md`.

## 1. 模块落点

```text
crates/virtio/src/
├── queue.rs        # QueueConfig (传输层) 与 QueueCursor (游标纯状态) 分离
├── lifecycle.rs    # DeviceLifecycle<Core, Running, Resetting>
├── pci.rs          # VirtioPciLayout, VirtioPciTransport, VirtioMmioEffect, IoeventfdSpec
└── devices/
    ├── blk.rs      # BlkCore (纯状态 + 游标), BlkSnapshot, Worker 边界
    └── console.rs  # ConsoleCore (纯状态 + RX 缓冲), ConsoleSnapshot, Worker 边界
```

要点:
- Virtio 1.4 队列配置与游标分离.
- `VirtioPciLayout`: 单 64-bit BAR0, `notify_off_multiplier >= 4`.
- `VirtioPciTransport`: `write_bar -> VirtioMmioEffect`, 异步 `Resetting` + `finish_reset()`.
- `GuestMemorySnapshot` 是 `memory` 的本地类型, 在 `memory` 中为其实现 `vm_memory::GuestMemory` 供 `virtio-queue` 使用 (无孤儿规则冲突).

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
    pub msix_transitions: Vec<pci::MsixVectorTransition>,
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
