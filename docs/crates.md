# Crate 规划与依赖关系

本文只描述 workspace 的 crate 划分, 依赖方向与目录结构. 各领域的类型与协议设计见 `docs/drafts/` 下对应草案.

## 1. 划分判据

不按硬件名词拆出大量细碎 crate. 只有需要借 Cargo 依赖图在**编译期强制**某条架构不变量时, 才拆出独立 crate:

1. **纯数据原语零 I/O**: 地址/标识空间 (`Gpa`, `PioPort`, `Gsi`, `Bdf` 等) 与分配账本放在叶子 crate `primitive`, 物理隔绝 `kvm-ioctls`, `tokio` 与系统调用, 服务于性质测试与形式化建模.
2. **协议/设备层与 KVM 解耦**: `acpi`, `pci`, `memory`, `virtio`, `seccomp` 不依赖 `kvm-ioctls` / `kvm-bindings`. 它们向上返回纯数据 (配置变更效果, 内存规划 diff 等), 由 `vmm` 外壳统一下发 ioctl; 设备只持有能力句柄 (guest 内存视图, `EventFd`), 不持有 `VmFd`, 也不接收回调 trait. 这同时保证设备状态可序列化且与 VMM 进程解耦 (`docs/scope.md` 0.2).
3. **控制面契约隔离**: `api` 是叶子契约 crate, 其类型只在边界入口被转换为领域类型, 不穿透到领域内部状态与快照.
4. **拒绝超前抽象**: 基线只面向 `x86_64` (`docs/scope.md` 0.1), 启动/CPUID/寄存器又与 `kvm-bindings` 紧耦合, 因此 `arch/x86_64` 先作为 `vmm` 内部模块演进, 不预设跨架构 trait 框架.

不满足以上判据的职责保持为模块, 例如: `arch`, `endpoint` (宿主字符端点), `snapshot` 编排均留在 `vmm`; `blk` / `console` 留在 `virtio`. 当出现第二个使用者或需要新的编译期隔离时再拆.

## 2. Crate 清单

| Crate | 状态 | 职责 | 工作区依赖 | 关键外部依赖 |
| :--- | :--- | :--- | :--- | :--- |
| `dragonball-evolved` | 已有 | 根包: 命令行, API server, 进程装配 | `api`, `hyper-uds`, `logger`, `logger-backend`, `vmm`, `threads` | `tokio`, `clap` |
| `api` | 已有 | 控制面契约 (DTO, `VmmRequest`), 默认无 feature | `api-macros` | 可选 `serde`, `schemars`, `oneshot` |
| `api-schema` | 已有 | JSON Schema / OpenAPI 导出 | `api` | `schemars` |
| `hyper-uds` | 已有 | UDS 上的 HTTP 传输 | - | `tokio`, `http` |
| `logger` | 已有 | 限流日志门面 | - | `log` |
| `logger-backend` | 已有 | 日志后端与 crash handler | `api` (无 feature), `threads` | `rustix`, `libc` |
| `primitive` | 已有 | 强类型硬件坐标/ID (`Gpa`, `PioPort`, `Gsi`, `MsiMessage`, `Bdf`, `MemslotId`, `VcpuId`, `DeviceId` 等) 与可重放的不可变区间/ID 账本 | - | `serde`, `thiserror` |
| `acpi` | 规划, 暂留在 `vmm::arch::x86_64::acpi`, 有第二个使用者时再拆 | 由纯拓扑描述生成 RSDP, XSDT, FACP, MADT, MCFG 与 DSDT AML 字节 | `primitive` | `acpi_tables` (仅 `aml`), `thiserror` |
| `pci` | 已有 (ECAM, 配置空间, BAR, MSI-X, 总线 0) | 配置空间, BAR 编址与有效地址投影, ECAM 解码, MSI-X 表/PBA 纯状态机 (后续被 virtio-pci, vfio-pci 共用) | `primitive` | `serde`, `thiserror` |
| `memory` | 已有 | 纯数据 `MemoryPlan` 及其 diff; 宿主 `mmap` 后备与无锁 guest 内存视图 | `primitive`, `api` (可选, 无 feature) | `rustix`, `vm-memory` |
| `virtio` | 已有 (传输层, 队列, `blk`, `console`) | Virtio 1.4 队列与特性协商, virtio-pci 现代传输层, 基线设备 `blk` / `console` (控制态与 Worker 分离) | `primitive`, `pci`, `memory`, `logger`, `api` (可选, 无 feature) | `virtio-queue`, `libc`, `rustix`, `vmm-sys-util` (仅 `EventFd`) |
| `seccomp` | 已有 | 描述, 编译并安装线程的 BPF 规则 (`docs/drafts/seccomp.md`) | - | `seccompiler`, `libc` |
| `threads` | 已有 | 进程的全部线程: 名字, seccomp 规则与创建方法 | `seccomp` | `kvm-bindings` (仅结构体大小), `libc` |
| `vmm` | 已有骨架 | 生命周期状态机 (`docs/lifecycle.md`), 纯决策层, KVM `Owner`, x86_64 引导与传统设备 (`ttyS0`, ACPI PM), 宿主字符端点, vCPU 线程, 快照编排 | `api` (`request`), `primitive`, `acpi`, `pci`, `memory`, `virtio`, `threads`, `logger` | `kvm-ioctls`, `kvm-bindings`, `linux-loader`, `vm-superio`, `tokio` |

## 3. 依赖规则

1. `api` 是工作区的叶子 crate, 不依赖工作区内其他 crate (自身的 `api-macros` 除外).
2. 只有根包 `dragonball-evolved` 可以依赖 `logger-backend`; 其他 crate 只依赖 `logger`. `threads` 的测试也用它, 只作为 dev-dependency.
3. 只有 `vmm` 可以依赖 `kvm-ioctls` / `kvm-bindings`. 唯一的例外是 `threads` 依赖 `kvm-bindings`: ioctl 编号含有结构体大小, 它的规则表要用.
4. `api` 按层隔离:
   - `primitive`, `acpi`, `pci`, `seccomp`, `threads` 不依赖 `api`.
   - `memory`, `virtio`, `logger-backend` 可以依赖不开 feature 的 `api`, 仅用于在边界入口把外部 DTO 转换为领域配置 (先例: `logger_backend::Config::from_api`); `api` 类型不得进入领域内部状态机或快照结构.
   - 只有根包与 `vmm` 启用 `request` feature 并消费 `VmmRequest`.
5. `primitive` 不依赖任何 OS 接口 (`rustix`, `libc`, `tokio`, `kvm-*`).
6. 类型转换的位置 (同时规避孤儿规则):
   - `api` DTO -> 领域配置: 写在领域 crate 内 (`from_api` 或 `TryFrom<api::...>`), 不在 `vmm` 写中间胶水.
   - 领域类型 -> `kvm_bindings` 结构: 写在 `vmm::kvm` 的私有转换函数中 (如 `to_kvm_memory_region`), 不写跨两个外部类型的 `From` impl.
7. rust-vmm 等外部 crate (如 `vm-memory`, `acpi_tables`) 优先直接使用上游版本. 上游妨碍正确性或设计时, clone 到本地, 用 `[patch.crates-io]` 换成修改版, 不为迁就它而扭曲自己的设计.
8. 产品代码只能通过 `threads` 创建线程, 由 `clippy.toml` 的 `disallowed-methods` 检查. 测试不受限制.

## 4. 依赖图

只画工作区内部依赖, 不含 dev-dependency; 虚线为可选的无 feature `api` 依赖.

```mermaid
flowchart TD
    root["dragonball-evolved"] --> hyper_uds["hyper-uds"]
    root --> logger_backend["logger-backend"]
    root --> threads
    root --> vmm
    root --> api
    root --> logger
    api_schema["api-schema"] --> api
    logger_backend --> api
    logger_backend --> threads
    threads --> seccomp
    api --> api_macros["api-macros"]

    vmm --> api
    vmm --> acpi
    vmm --> virtio
    vmm --> pci
    vmm --> memory
    vmm --> primitive
    vmm --> threads
    vmm --> logger

    virtio --> pci
    virtio --> memory
    virtio --> primitive
    virtio --> logger
    virtio -.-> api
    memory -.-> api
    memory --> primitive
    pci --> primitive
    acpi --> primitive
```

## 5. 目录结构

```text
crates/
├── api/              # (已有) 控制面契约, 含 api-macros
├── api-schema/       # (已有)
├── hyper-uds/        # (已有)
├── logger/           # (已有)
├── logger-backend/   # (已有)
├── primitive/        # 强类型坐标/ID, 账本
├── acpi/             # ACPI 表与 AML 构建
├── pci/              # (已有) 配置空间, BAR, ECAM, MSI-X
├── memory/           # (已有) MemoryPlan, 宿主映射, guest 内存视图
├── seccomp/          # (已有) BPF 编译与线程级安装
├── threads/          # (已有) 全部线程的清单, 规则与创建
├── virtio/           # (已有) 队列, virtio-pci 传输, blk, console
└── vmm/
    └── src/
        ├── lib.rs        # start() 与 vmm-main 事件循环
        ├── process_ctx.rs, vmm_server.rs  # (已有)
        ├── decision/     # 纯函数决策层: VmSpec 校验, MachinePlan 推导与重放, 路由视图 diff, ExitFacts
        ├── state/        # Vmm / Guest typestate 与证明令牌 (取代占位 lifecycle.rs)
        ├── kvm/          # 唯一的 KVM Owner 封装 (由 kvm_context.rs 迁入)
        ├── machine/      # Machine 组装与慢路径 exit 分发
        ├── vcpu/         # vCPU 线程生命周期
        ├── endpoint.rs   # (已有) 宿主字符端点 (stdio / file, unix 未实现)
        ├── arch/x86_64/  # 地址布局, CPUID, PVH 引导, ACPI PM, 16550 串口
        └── snapshot/     # 快照导出与有序恢复
```

模块命名遵循 `.references/rustguide.md`: 叶子模块按主类型或职责命名, 非叶子模块只做模块声明与重导出. 各 crate 内部的模块细分见对应领域草案.

## 6. 验证

依赖规则应能用 `cargo tree` 机械检查, 例如:

- `cargo tree -e normal -i kvm-ioctls`: 直接依赖者只有 `vmm`.
- `cargo tree -e normal -p primitive`: 不出现 `rustix`, `libc`, `tokio`, `kvm-*`, `api`.
- `cargo tree -e normal -p acpi -p pci -p seccomp`: 不出现 `api`, `kvm-*`.
- `cargo tree -e features -i api`: 除根包, `api-schema` 与 `vmm` 外, 其他依赖者不启用任何 `api` feature.
- `cargo tree -e normal --workspace -i logger-backend`: 依赖者只有根包.
