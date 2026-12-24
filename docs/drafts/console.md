# 控制台与宿主字符端点 (草案)

> 状态: 草案, §1-§4 中标明的部分除外, 均已实现 (2026-12-22). 拆分自原 `docs/drafts/crates.md` (切面 5.2), 参考 QEMU (`chardev`, `mux`), Cloud Hypervisor (`--serial` / `--console`), Firecracker (`Serial`).

## 1. 配置形态

设备与它的宿主端点是两件事, 分开描述. 设备写了才有, 不写就没有:

```toml
[machine.boot]
kernel  = "/path/to/vmlinux"
cmdline = "console=hvc0 root=/dev/vda rw reboot=k panic=1"

[machine.serial]                # ttyS0
endpoint = { type = "file", path = "/run/vm/serial.log" }

[[machine.virtio_consoles]]     # hvc0, 下一项是 hvc1
id = "main"
endpoint = { type = "stdio" }
```

| `endpoint` | 输出 | 输入 |
| :--- | :--- | :--- |
| `stdio` | VMM 的 stdout | VMM 的 stdin (仅 virtio-console; 串口暂无输入) |
| `null` | 丢弃 | 无 |
| `file` | 追加到普通文件, 不存在则创建 | 无 |

- **短写法**: `machine.console = "<设备>,<端点>"`, 例如 `"serial,stdio"`, `"virtio,file=/run/vm/console.log"`. 它只是另一种写法: `serial,...` 等于 `serial` 小节, `virtio,...` 等于排在最前面的一个 virtio-console, ID 是 `console`. 可以与完整写法同时使用, 但串口描述两次会报错, 不会悄悄覆盖.
- **不推导内核参数**. 用哪个控制台, 从哪个磁盘启动, 都由 `cmdline` 说明; 不写 `cmdline` 时固定为 `reboot=k panic=1`. TUI / GUI 与配置生成器负责替用户填写.
- 跨字段的约束只有: 最多一个设备使用 `stdio`; virtio-console 最多 8 个 (Linux 的 `HVC_ALLOC_TTY_ADAPTERS`); 磁盘与 virtio-console 合计最多 31 个 (总线 0 的设备号).
- 没有命名端点, 也不实现 QEMU 的 `mux`, 避免劫持 `Ctrl-a` 与写阻塞.
- API 与配置一一对应: `SetSerial`, `AddVirtioConsole`, `SetConsole`.

`unix` 端点 (VMM 监听一个 Unix socket) 尚未实现, API 中的定义已注释掉.

以后可以加而不影响现有写法的字段: `on_full = "drop" | "block"` (数据通道, §2.1); 一个 virtio-console 设备带多个端口的 `ports` (需要 `F_MULTIPORT`).

## 2. 设备与端点

```text
crates/vmm/src/
├── endpoint.rs        # 打开端点; RawTerminal: 保存与还原终端设置
├── console.rs         # 有界输出队列与 `console` 线程
└── devices/serial.rs  # ttyS0
crates/virtio/src/console.rs   # ConsoleBackend (宿主一侧), ConsoleCore (加上队列与内存视图)
```

- 每个 `stdio` / `file` 端点有自己的 `console` 线程负责写; 每个 virtio-console 有自己的 Worker, 负责队列与读输入 (`virtio.md` §2).
- **终端**: virtio-console 使用 `stdio` 且 stdin 是终端时, 从启动到退出期间终端处于 raw 模式, 按键 (包括 Ctrl-C) 都交给 guest. 要停止 VMM, 就在 guest 内关机, 用 API, 或从别处发信号. VMM 被 `SIGKILL` 或崩溃时来不及还原, 需要 `stty sane`. `serial,stdio` 没有输入, 不改终端设置, Ctrl-C 仍然停止 VMM.
- 实测 (2026-12-22, debug 构建): 在 `hvc0` 上的 bash 中 `seq 1 200000` 的输出一字不差, 用时约 2.4 s; 作业控制与 Ctrl-C 正常.
- 尚未提供窗口大小 (`VIRTIO_CONSOLE_F_SIZE`), 所以 guest 中 `stty size` 是 `0 0`.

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

### 2.3 `hvc0` 会丢失什么 (2026-12-22, 实测与源码)

- **驱动启用之前的内核日志**. `hvc_console` 带 `CON_PRINTBUFFER`, 本应补发, 但 `virtio_console` 先注册控制台, 之后才登记端口, 补发时 `put_chars` 找不到端口而返回 `-EPIPE`, 内容被丢弃 (`drivers/char/virtio_console.c` 的 `init_port_console`). 实测从约 0.3 s 处开始有输出.
- **最后一行 `reboot: Restarting system`**. 内核在打印它之前已经复位了 virtio 设备.
- **过早到达的输入**. 端口登记完成之前, guest 驱动会丢弃收到的数据 (同一文件的 `in_intr`). 实测启动时就已在管道里的输入丢失, 延后 1.2 s 再写则正常 [原因由源码推断]. 单端口设备无从得知 guest 是否就绪, 所以脚本应先等到提示符再输入.

需要完整日志时, 再配一个写文件的串口, 并在 `cmdline` 中同时写 `console=ttyS0 console=hvc0`; 登录用的 `/dev/console` 是写在最后的那个.
