# PCI: BAR 重编址与 MSI-X 中断路由 (草案)

> 状态: 草案. 拆分自原 `docs/drafts/crates.md` (切面 1, 2), 参考 PCIe 7.1, Linux KVM ABI 与 QEMU, Cloud Hypervisor, Firecracker 源码. §1-§4 与 §6 已实现; §5 中根端口的部分尚未实现.
>
> 前置: `threading.md` (快慢路径与 Effect 上报).

## 1. 模块落点

```text
crates/pci/src/                      # 纯状态, 不碰 KVM
├── ecam.rs       # Ecam: 地址 <-> (Bdf, 偏移)
├── registers.rs  # 带写掩码的字节寄存器, 配置空间与 MSI-X 表共用
├── config.rs     # Type 0 头, BAR 寄存器, 能力链表
├── bar.rs        # Bar: 编号, 位宽, 大小
├── msix.rs       # MsixLayout, 表与 PBA 的解码
├── function.rs   # Function = 配置空间 + BAR + MSI-X
└── root_bus.rs   # RootBus: 总线 0 上的 function

crates/vmm/src/devices/
├── msi_routes.rs # MsiRoutes::plan (纯函数)
├── doorbells.rs  # 门铃的 plan (纯函数)
└── pci.rs        # PciHost: 执行 plan, 持有 GSI 账本, 中断与门铃的 eventfd
```

## 2. BAR: 由当前寄存器算出, 不逐次上报变化

写配置寄存器只改字节, 不返回 "这次影响了什么". 需要知道结果的地方直接按当前寄存器计算:

- `Function::decode_memory(window, addr)`: 地址落在哪个 BAR 的哪个偏移.
- BAR 生效的条件是 `MSE` 为 1, 且整个区间落在主桥的 32 位 MMIO 窗口内. 这一个条件同时排除了探测大小 (全 1), 未分配 (0), 64 位地址只写了一半, 以及与 RAM 或 ECAM 重叠.
- guest 把两个 BAR 设到重叠的地址时, 编号最小的 function 应答.

**门铃** (`KVM_IOEVENTFD`) 用同样的做法. 每次写配置空间之后:

- `RootBus::locate` 是 `decode_memory` 的逆: 某个 BAR 中的偏移现在位于哪个地址. 被编号更小的 BAR 盖住时返回 `None`, 所以同一地址最多有一个门铃, 不会因重叠而得到 `EEXIST`.
- `doorbells::plan` 与已注册的求差, 先注销, 后注册. 注销使用注册时的地址.
- 注册失败只打警告. 该门铃继续走慢路径, 由设备自己写同一个 eventfd, guest 下一次写配置空间时重试.
- 门铃只取决于 PCI 状态, 不取决于设备是否启用. 设备未启用时的信号无害: Worker 启用后本来就会先看一遍队列.

## 3. MSI-X: 投影, 求差, 执行

一个向量可以投递, 当且仅当 MSI-X 已启用, 功能屏蔽位与向量屏蔽位都为 0, 且 Bus Master Enable 为 1 (`Function::deliverable_msis`). 每次写配置空间或 MSI-X 表之后:

```text
deliverable_msis (所有 function) -> 应有的 {GSI: 消息}
MsiRoutes::plan(应有的) -> MsiPlan { unbind, set_messages, bind }
按字段顺序执行 -> 更新 MsiRoutes -> 应答 vCPU
```

- **顺序**: 先解绑, 再改路由表, 最后绑定. 绑定时消息一定是新的.
- **路由表只在消息变化时提交**: 解绑的 GSI 保留最后一条消息, 所以反复屏蔽与解除屏蔽只有 irqfd 操作. 一次写影响多个向量时只提交一次.
- **路由表总是带上 PIC 与 IOAPIC 的 40 条默认路由**. `KVM_SET_GSI_ROUTING` 是整体替换, 漏掉它们会丢失 `ttyS0` 的中断.
- **GSI** 在添加 function 时逐向量分配, 从 24 开始, 记录在 `IdLedger` 中, 之后不变.
- **`MsiRoutes` 只记录 KVM 已接受的状态**. 某一步失败时打警告, VM 继续运行, guest 下一次写寄存器时会重试.

**屏蔽期间的中断**: 设备始终只写自己的 eventfd, 不知道是否被屏蔽. 解绑后信号积在 eventfd 里; 重新绑定时, KVM 发现 eventfd 可读就投递一次. 解绑会等已收到的信号投递完, 并清零计数. 所以:

- 不需要 `KVM_SIGNAL_MSI` 补发, 否则会重复.
- `pci` 不保存 pending 位. 读 PBA 时, 对没有绑定的向量查询 eventfd 是否可读.

以上行为由 `devices/pci.rs` 中的 KVM 测试确认.

## 4. 已验证的性质

| 性质 | 方式 |
| :--- | :--- |
| 任意写只改变范围内的可写位, 越界读为全 1 | 性质测试与 Kani (`registers.rs`) |
| 任意历史之后执行 `plan`, KVM 发送的恰好是应有的消息, 且再次 `plan` 为空 | 性质测试 (`msi_routes.rs`) |
| 只解绑已绑定的 GSI, 只绑定未绑定且已有消息的 GSI | 同上 |
| 屏蔽与解除屏蔽不提交路由表 | 同上 |
| `locate` 与 `decode_memory` 互逆, 包括 BAR 重叠与部分越界时 | 性质测试 (`root_bus.rs`) |
| 门铃的 `plan` 恰好得到应有的集合, 过程中同一地址不会有两个 | 性质测试 (`doorbells.rs`) |
| 门铃随 BAR 移动, 重叠时编号小的应答, 关闭 `MSE` 后回到慢路径 | KVM 测试 (`devices/pci.rs`) |
| 屏蔽期间的多次信号在解除屏蔽后只投递一次 | KVM 测试 (`devices/pci.rs`) |
| 设置 MSI 路由后 IOAPIC 的中断仍能送达 | KVM 测试 (`kvm/vm.rs`) |

## 5. 拓扑与身份 (2026-12-21)

### 5.1 拓扑

直通的板卡大多是 PCIe Endpoint, 不是 RCiEP, 物理上接在根端口下面. 把它们直接放到总线 0 会丢失功能:

- QEMU 会把这样的 Endpoint 改写成 RCiEP, 并清空链路寄存器 (`hw/vfio/pci-caps.c`).
- Linux 不允许 RCiEP 使用原子操作 (`pci_enable_atomic_ops_to_root`), 部分 GPU 计算栈依赖它.
- AER, 链路状态与 `pciehp` 热插拔都由根端口提供.

因此采用两层拓扑:

| 位置 | 放什么 |
| :--- | :--- |
| 总线 0 | 主桥, 根端口, 启动时就有且不热插拔的 virtio 设备 (作为 RCiEP) |
| 根端口之后 | 直通设备与可热插拔的设备, 每个端口一个设备 |

- 总线数为 1 加上根端口数. 没有直通与热插拔的 VM 没有根端口, 不付额外代价 (`slow-exit.md` §3.6).
- 基线只有一个 segment, 不实现 PCIe switch. 身份与路由按多 segment 和任意层数的桥设计, 以后加入时不需要改.
- 热插拔用 ACPI-GED (`docs/scope.md` §4) 还是根端口自带的 `pciehp`, 二者只能选一个: Linux 的 `acpiphp` 会跳过启用了 `pciehp` 的端口. 留到热插拔里程碑决定, 那时还要确定为空端口预留多大的内存窗口, 因为 Linux 默认只留 2 MiB, 不够大 BAR 的板卡使用.

### 5.2 总线号由 guest 决定

根端口的次级总线号是 guest 可写的寄存器, 所以 **BDF 不是稳定的身份**:

- 分配记录与快照用路径标识一个 function: segment 加上从总线 0 起逐级的 (设备号, 功能号) 列表. 总线 0 上的设备列表长度为 1, 根端口之后的设备长度为 2. 这些由 VMM 分配, 不会变.
- BDF 由路径和各级桥的当前寄存器算出, 只用于解码 ECAM 访问和生成 requester ID. `docs/scope.md` §0.2 中 "BDF 作为数据记录" 指的是路径.
- 总线号可能暂时无效或重复 (枚举过程中就会出现). 解码必须对任意寄存器值都有确定结果: 按端口顺序取第一个匹配, 没有匹配就返回全 1.

### 5.3 BAR 是否生效

BAR 生效需要同时满足:

- 自己的 `MSE` 为 1, 且处于 D0;
- 路径上每个桥的 `MSE` 为 1, 没有处于 Secondary Bus Reset;
- 地址落在每个桥的内存窗口内. 桥有两个内存窗口: 32 位不可预取窗口, 以及可以是 64 位的可预取窗口.

`Function::decode_memory` 只看设备自己和一个窗口, 有了根端口后需要再与每级桥的状态求交. 所以写桥的寄存器也可能改变下游设备的 ioeventfd 与 memslot. 同理, 设备能否发起 DMA 与 MSI 取决于自己和每个上级桥的 Bus Master Enable.

## 6. 配置访问只用 ECAM (2026-12-21)

基线不实现 0xcf8/0xcfc. 已在我们的 VMM 上用最小 PCI 模型验证: Linux 6.6, 6.9 与 7.4-rc5 只靠 ECAM 都能枚举 16 个根端口与其后的设备, 并分配总线号, 桥窗口与 BAR.

- **DSDT 必须用 `PNP0C02` 设备保留 ECAM 区间.** 实测 Linux 6.6 与 6.9: 有这项保留时, 枚举与资源分配都正常; 没有时, 内核报 "System does not support PCI", 一个设备也找不到. 6.10 起 (`199f968f1484`) 没有保留也能工作, 但我们支持 6.6+, 所以不能省.
- **6.10 之前的内核会打印一行 "PCI: Fatal: No config space access function found".** 这是早期检查没有通过, 加载 DSDT 之后会再试一次并成功, 可以忽略. 因此 DSDT 在加载时不能访问 PCI 配置空间.
- **ECAM 必须放在 4 GiB 以下.** 我们不提供 SMBIOS, Linux 读不到 BIOS 年份, 会拒绝 4 GiB 以上的 ECAM (`acpi_mcfg_valid_entry`). 它也不能与主桥 `_CRS` 的内存窗口重叠.
- **仍有约 140 次对 0xcf8/0xcfc 的探测**, 由未认领端口的默认行为应答, 不需要处理.
- **UEFI**: OVMF 的 PEI 阶段多数平台通过 0xcf8 访问 PCI, 只有 Microvm 平台的 DXE 阶段用 ECAM. 支持 UEFI 时, 要么选用或定制 ECAM 平台, 要么补上 0xcf8. Windows 是否需要它未验证.
- 0xcf8 若要补上, 只是同一份配置空间的另一个解码入口, 不影响其余设计.
