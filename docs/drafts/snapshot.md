# 暂停与本地快照 (草案)

> 状态: 草案. 拆分自原 `docs/drafts/crates.md` (切面 5.1), 参考 Linux KVM ABI 与 QEMU, Cloud Hypervisor, Firecracker 源码, 结论未经原型验证.
>
> 前置: `docs/lifecycle.md` (`Guest::Busy` / `Paused`), `threading.md`, `virtio.md` (Worker 归还 `Core`).

## 1. 模块落点

```text
crates/vmm/src/
├── state/
│   ├── guest.rs     # Guest { Running, Paused(PausedGuest), Busy }
│   └── proofs.rs    # AllParked, AllExited 等不可伪造令牌
├── kvm/
│   └── frozen.rs    # FrozenKvmState, FrozenVmState, FrozenVcpuState
└── snapshot/        # export_snapshot(&PausedGuest) 与有序冷恢复
```

## 2. `Busy(Pausing) -> Paused` 两阶段冻结协议

先 quiesce vCPU / Worker / Chardev, 再按严格依赖序冻结完整 `FrozenKvmState`, 从而保证 `export_snapshot(paused: &PausedGuest)` 是纯只读, 无 ioctl, 可幂等调用的函数.

**Stage 1 (Quiesce)**:
- 向所有 vCPU 置 `immediate_exit = 1` 并发信号; vCPU 完成当前在途 `VcpuSlowExit` 后, **必须再次进入 `KVM_RUN` (带 `immediate_exit = 1`) 收到 `-EINTR` 以收敛 `complete_userspace_io`**, 才回报 `VcpuQuiesced`.
- 同时停靠全部设备 Worker (排空 `io_uring`, 按值归还 `Core` 切回 `Inactive(Core)`) 与所有 `chardev` 宿主输入任务.
- 期间 `vmm-main` 持续异步服务在途 `VcpuSlowExit`, 杜绝停顿死锁.

**Stage 2 (Freeze KVM)**:
- 全部 vCPU, Worker, Chardev 静止 (无任何新中断可能注入) 后, 立即采样 VM 级 `KVM_GET_CLOCK`, `KVM_GET_PIT2`, `KVM_GET_IRQCHIP` (PIC1/PIC2/IOAPIC), 并通知各已停靠 vCPU 线程在本地核按严格依赖序 (`MP_STATE -> REGS -> SREGS -> XSAVE2 -> XCRS -> DEBUGREGS -> LAPIC -> CPUID2 -> MSRS [分离 TSC_DEADLINE] -> VCPU_EVENTS -> TSC_KHZ`) 提取 `FrozenVcpuState`.
- 构造 `AllParked` 证明与不可变 `FrozenKvmState`, 迁入 `PausedGuest`.

## 3. 快照导出

```rust
// crates/vmm/src/snapshot/mod.rs
/// Pure read-only export consuming `&PausedGuest`: zero locks, zero KVM ioctls, idempotent.
pub fn export_snapshot(paused: &PausedGuest) -> MachineSnapshot;
```

编译期约束: `export_snapshot` 只消费不可变 `&PausedGuest` 引用.

## 4. 恢复

- **`Paused -> Running`**: 回写冻结的 `KVM_SET_CLOCK` (清 `KVM_CLOCK_REALTIME` 避免时间跳变), 按需每 vCPU 调用 `KVM_KVMCLOCK_CTRL`, 重新激活 Worker 与 Chardev 输入任务, 唤醒 vCPU.
- **冷恢复顺序**: `replay_machine_plan` 校验并重放账本 -> 注册全部 memslot -> 创建 vCPU / IRQChip / PIT2 -> 按严格依赖序恢复 vCPU (`CPUID2` 最先, `LAPIC` 在 `SREGS` 后 `MSRS` 前, `TSC_DEADLINE` 在 `TSC` 与 `LAPIC` 后, `VCPU_EVENTS` 在 `REGS` / `SREGS` 后) -> 对齐多核 TSC offset -> 恢复 VM `PIT2` / `CLOCK` / `IRQCHIP` -> **最后**恢复设备纯状态并重绑宿主字符/磁盘端点 -> 停在 `PausedGuest`.
