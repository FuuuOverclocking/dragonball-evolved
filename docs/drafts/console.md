# 双控制台与宿主字符端点 (草案)

> 状态: 草案. 拆分自原 `docs/drafts/crates.md` (切面 5.2), 参考 QEMU (`chardev`, `mux`), Cloud Hypervisor (`--serial` / `--console`), Firecracker (`Serial`), 结论未经原型验证.

## 1. 目标

同时支持:
- 传统 `ttyS0` (`0x3f8`, 承载内核早期 `earlycon` / `console=ttyS0` 日志及调试).
- `virtio-console` (`hvc0`, 半虚拟化控制台).

**不实现 QEMU `mux`**, 避免劫持 `Ctrl-a` 与写阻塞.

## 2. 纯状态与宿主端点 `Owner` 分离

- `ttyS0` (`vmm/src/arch/x86_64/serial.rs`): 仅保存 16550 UART 寄存器 + RX FIFO (`SerialSnapshot`), 分配记录 (PIO `0x3f8..0x400`, GSI 4); 宿主 I/O 委托 chardev 端点.
- `virtio-console` (`crates/virtio/src/devices/console.rs`): 仅保存特性位, 队列游标, 窗口尺寸与未消费 RX 缓冲 (`ConsoleSnapshot`).
- `vmm/src/chardev/`: 独占管理不可序列化的宿主端点 `Owner`:
  - `StdioClaim`: 进程级唯一线性令牌, 不可 `Clone`; 消耗它才可构建 `StdioEndpoint` 与绑定具体 tty fd 的 `RawTerminalGuard` (精确保存原 `termios` 并在 `Drop` / 退出时还原).
  - `UnixEndpoint`: `UnixListener` + 当前单客户端流 + 1 MiB 断连环形输出缓冲 `SerialBuffer`.

```text
crates/vmm/src/chardev/
├── terminal.rs   # RawTerminalGuard (精准保存/还原 termios)
└── endpoint.rs   # ChardevEndpoint (Stdio/Unix/Null) + SerialBuffer
```

## 3. `Stdio` 独占: 双层保证

1. 决策层 `VmSpec::validate()` 纯函数检查, 拒绝 `serial` 与 `virtio-console` 同时配置 `Stdio`.
2. 外壳层线性不可克隆的 `StdioClaim` 能力令牌.

## 4. 与 `crates/api` 的演进衔接

当前 `crates/api/src/machine.rs` 仅含单一 `SetConsole(ConsoleConfig)`. 领域层 `VmSpec` 先行拆为 `serial: ConsoleEndpointSpec` 与 `virtio_console: ConsoleEndpointSpec` 双槽位; 后续落地基线 API 时再扩充 `SetSerial` / `SetConsole` (暂不破坏当前 `api` schema 契约与测试).
