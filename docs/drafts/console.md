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

### 2.1 输出不阻塞 `vmm-main` (已实现, 2026-12-20)

stdout 可能一直没人读 (管道写满, 终端被 Ctrl-S 暂停), 因此只有专用的 `console` 线程可以等它 (`crates/vmm/src/console.rs`):

- 串口只把字节放进 1 MiB 的有界队列; 放不下的丢弃并计数, 与真实 UART 对端不接收时一致.
- 退出时最多等 1 秒写完剩余输出, 之后放弃. 该线程不接触 guest 内存, 不参与 `AllExited`.
- 日志同理 (2026-12-21): stderr 无人读时, `logger` 线程可能卡住, 但 `vmm-main` 只管排队. 所以 `UpdateLogger` 成功表示 "已排队", 不是 "已生效". 退出前的刷新最多等 1 秒.
- 仍会卡在 stderr 上的有两处, 决定不修: `main` 返回错误时由 Rust 运行时打印, 以及崩溃处理直接写 stderr. 读取 stderr 是启动方的责任, 我们只保证它不影响 VM 的运行.
- 不给 stdout 设 `O_NONBLOCK`: 该标志属于共享的打开文件, 会影响同一终端上的 shell 与其他进程.

**丢弃只适用于日志用途的控制台.** 以后的端点都遵守 "`vmm-main` 从不等待宿主端点", 但缓冲满时怎么办由端点用途决定:

- **控制台** (`ttyS0`, 作为内核控制台的 `hvc0`): 丢弃. guest 在关中断的情况下自旋等待宿主归还描述符, 反压会让 vCPU 空转.
- **数据通道** (`virtio-console` 作为外部设备进程的管道, 如 Cuttlefish): 一个字节都不能丢. 缓冲满时停止从 virtio 队列取描述符, 等宿主端可写再继续, 由设备 worker 等待, 不经过 `vmm-main`. 暂停与快照时, 已取出但未写出的数据必须排空或随快照保存.

### 2.2 `ttyS0` 的定位 (2026-12-21)

`ttyS0` 每输出一个字节都要退出到用户态, 完整内核日志约产生 3.7 万次退出 (`slow-exit.md` §3.5). 保留它用于早期启动日志与调试, 以后在用户文档中推荐减少使用: 启动时加 `quiet`, 有了 `virtio-console` 后改用它.

## 3. `Stdio` 独占: 双层保证

1. 决策层 `VmSpec::validate()` 纯函数检查, 拒绝 `serial` 与 `virtio-console` 同时配置 `Stdio`.
2. 外壳层线性不可克隆的 `StdioClaim` 能力令牌.

## 4. 与 `crates/api` 的演进衔接

当前 `crates/api/src/machine.rs` 仅含单一 `SetConsole(ConsoleConfig)`. 领域层 `VmSpec` 先行拆为 `serial: ConsoleEndpointSpec` 与 `virtio_console: ConsoleEndpointSpec` 双槽位; 后续落地基线 API 时再扩充 `SetSerial` / `SetConsole` (暂不破坏当前 `api` schema 契约与测试).
