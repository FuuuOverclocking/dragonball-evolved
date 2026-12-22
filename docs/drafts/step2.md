# Step 2 工作草案: 静止、暂停与恢复

> 状态: 执行中, 已过两轮审阅 (2026-12-19). 本文档是 Step 2 的唯一事实来源: 范围、机制提案、探索索引、待决问题、决策记录与进展都记在这里. 输入: `docs/drafts/lifecycle-concurrency.md` (下称 LC) §4/§6/§7/§8, `docs/lifecycle.md`, 当前 `crates/vmm`.

---

## 0. 摘要

- **目标**: 在 `vmm-main` 上实现 `Pausing` / `Paused` / `Resume` (vCPU 部分), 并让它在 Stopping 抢占、等待者超时、`Resume` 中止等并发情况下可证明地正确.
- **顺序**: 先写 `QuiesceAndStop.tla` 并通过 TLC, 再重塑 `vmm-main` 机制, 最后在新机制上实现暂停与恢复. 每一步结束时系统都可运行.
- **不做**: Worker 与 retire 的代码 (还没有 virtio 设备, 只进规约)、时钟修正 (等时钟专题)、`Paused<Frozen>` 状态提取、Handover、`ResetVm`.

## 1. 工作方式

### 1.1 三个位置

| 位置 | 用途 | 写入者 |
| :--- | :--- | :--- |
| `docs/drafts/step2.md` (本文) | 范围、提案、探索索引、决策与进展 | 只在 `main` 工作区修改, 由主会话维护 |
| `.claude/worktrees/<name>` | 探索不同的实现路线或写法, 每个 worktree 一个分支 `explore/<name>` | 主会话或后台 sub-agent |
| `main` | 经你审过的结论, 以干净的提交落地 | 主会话, 提交前经你确认 |

`.claude/` 已在 `.gitignore` 中, worktree 不会污染主工作区.

### 1.2 探索规则

1. 每个探索先在 §6 登记: 要回答的问题、基线提交、分支名、验收标准. 没登记的不开.
2. 探索从 `main` 的某个提交分出, 只回答登记的问题, 不顺手改无关代码.
3. 结论写回 §6 (采纳、放弃或部分采纳, 附理由). 采纳的代码**在 `main` 上重新整理后提交**, 不直接合并探索分支, 以保持 `main` 历史干净.
4. 放弃的分支在结论写回后删除; worktree 用完即清理.

### 1.3 后台 sub-agent 规则

1. 只在自己的 worktree 内读写; 不改 `main` 工作区, 不改本文, 不 `git push`, 不动其它分支.
2. 可以在自己的分支上提交, 方便对比和复现; 提交信息沿用本仓格式.
3. 任务说明必须包含: 问题、约束 (`AGENTS.md`、`.references/rustguide.md`、本仓风格)、验收命令、产出形式 (分支 + 最终报告).
4. 结果由主会话读取、核对, 再摘要进本文; sub-agent 的报告不直接当结论.
5. 同时运行的 sub-agent 不超过 3 个, 避免本文的整合跟不上.

### 1.4 环境前置 (开工前必须处理)

| 编号 | 事项 | 原因 | 处理 |
| :--- | :--- | :--- | :--- |
| P0 | 提交当前工作区改动 (你的 `main.rs`/`init.rs` 整理 + `ProcessContext` 整合 + panic hook 1、4) | worktree 从提交分出, 看不到未提交的改动, 探索会基于过时的代码 | 已完成: `5ad14eb` |
| P1 | 安装 `tla2tools.jar` | 本机目前没有 (`docs/specs/q5/run.sh` 默认找 `~/.local/lib/tla2tools.jar`), TLC 跑不了; Java 21 已有 | 已完成: v1.8.0 (`TLC2 Version 2026.12.16`), 重跑 `docs/specs/q5/run.sh` 结果与其 README 一致 |
| P2 | worktree 中设 `DBE_GUEST_KERNEL=/code/dragonball-evolved/target/vmlinux` | `target/` 不随 worktree 走, KVM 集成测试找不到内核会**静默跳过** (`crates/vmm/src/arch/x86_64/pvh.rs:247`, `tests/vmm_lifecycle.rs:28`) | 写进 sub-agent 任务说明 |
| P3 | worktree 中链接 `.references` | 被 `.gitignore` 忽略, worktree 里没有 | `ln -s /code/dragonball-evolved/.references <worktree>/.references` |
| P5 | 探索分支须从指定提交开始 | Agent 工具建 worktree 时基于 `origin/main` (`45e4dca`, 落后本地 17 个提交), 而不是本地 `HEAD` | sub-agent 开工先 `git reset --hard <基线>`; 本轮三个分支都已确认在 `5ad14eb` 上 |
| P6 | worktree 中用短路径的 `CARGO_TARGET_DIR` | `.claude/worktrees/agent-.../target/tmp/...` 下的 API socket 路径超过 108 字节 (`SUN_LEN`), `tests/vmm_lifecycle.rs` 的 `api_starts_and_powers_off_a_vm` 因此失败, 与改动无关 | 如 `CARGO_TARGET_DIR=<scratchpad>/t-<name>`; 写进 sub-agent 任务说明 |
| P4 | 每个 worktree 独立 `target/` | 共享 `CARGO_TARGET_DIR` 会让并发构建互相等锁; 每个约 13G, 磁盘余 395G, 192 核 377G 内存, 3 个并发足够 | 默认即可 |

## 2. 起点: 当前代码事实

- **`vmm-main` 循环** (`crates/vmm/src/vmm_main.rs:69`): 顶层 `select!` 有 3 个输入源 (请求、信号、机器事件), 用 `requests_open`、`signals_open` 两个布尔变量管理开关. `on_input` 消耗 `Vmm` 返回下一个 `Vmm`, 但请求处理里直接执行副作用 (回复、建机).
- **建机同步执行** (`vmm_main.rs:281`): `StartVm` 的处理函数里完成 `MachineSpec::from_draft`、`build_pvh_machine` (读内核、映射内存、创建 vCPU) 和 `RunningMachine::start` (创建 vCPU 线程). 期间信号与请求只是推迟处理, 不会丢失 (信号走 `watch`, 请求在队列里). 实测 (release, 3 GiB): 1 / 32 / 128 个 vCPU 分别约 11 / 12 / 17 ms, 256 MiB 与 3 GiB 无明显差别 (内存按需映射). 建机不等待任何执行体, 不违反 C1 (C1 约束的是 `vmm-main` 等待 vCPU、Worker 或 `api-server`); 上一轮我说它 "动摇 C1" 是混淆了 "阻塞在内核" 与 "等待执行体".
- **机器层已有纯决策层** (`crates/vmm/src/lifecycle/stopping.rs`): `step(Phase, Event) -> Step { Continue(Phase, Vec<Action>) | Finished }`, 外壳 `RunningMachine::advance` (`machine/run.rs:217`) 执行 `Action`. 这正是 §4 M1 要推广到 `vmm-main` 顶层的形状; Pausing 可以在这一层扩展.
- **截止时间**: `RunningMachine` 自己持有 `deadline: Option<Instant>`, 在 `next_event` 的内层 `select!` 中 `sleep_until`.
- **`RunTarget`** (`crates/vmm/src/vcpu/run_target.rs:10`) 只有 `Run`/`Exit`, 注释已预留 `Park`. `VcpuReport` 为 `Started`/`SlowExit`/`Stop`/`Exited`, 没有 `Parked`.
- **准入**: 散在 `on_request` 的各个分支里 (`not_now`、`edit`、`start`).
- **panic 与内存**: `HostMemory` 包在 `ManuallyDrop` 里 (`machine/run.rs:59`), 只有持 `AllExited` 证明的 `release_host_memory` 会 munmap, 展开时不会释放. **更正**: 上一轮我说 `vmm-main` panic 会在 `AllExited` 之前 munmap、违反 C8, 这是错的; C8 在运行期已由类型守住. 剩下的问题只是 panic 后进程如何收场 (见 Q6).
- **Worker**: 尚不存在 (virtio 设备未实现). `Pausing` 的 Stage 1 在代码里只有 vCPU 这一项.

## 3. 范围与交付物

| 编号 | 交付物 | 验收 |
| :--- | :--- | :--- |
| T1 | `docs/specs/lifecycle/QuiesceAndStop.tla` + 各 `.cfg` + `run.sh` + `README.md` (变量/动作与代码的对应、TLC 结果) | 正例配置零错误; LC §7.2 负例 (a)-(f) 各自给出预期反例 |
| T2 | `vmm-main` 机制重塑 (§4) | 行为不变, 现有测试全绿 |
| T3 | `RunTarget::Park(epoch)` 与 `VcpuReport::Parked`, 纯层 `Pausing`/`Paused`/`Resume`, 准入表, API `PauseVm`/`ResumeVm` | 纯层单元测试与性质测试覆盖 C4/C7/C9/C11/C13/C14; KVM 集成测试: 运行中暂停与恢复、暂停中收到信号、暂停中 `Resume` 中止、`Busy` 中 `PowerOffVm` 被拒 |
| T4 | 按 LC §8 修订 `docs/lifecycle.md`, LC 中已落地部分转为引用 | 你审过 |

T1 与 T2 互不依赖, 可以并行; T3 依赖二者.

## 4. `vmm-main` 机制

原则: 只建规约和 Step 2 需要的形状, 不做通用框架; 能同步做的不引入状态.

### 4.1 判据: 何时需要 `Busy` 状态

- **需要 `Busy`**: 操作的推进依赖其它执行体 (vCPU 收敛、Worker 归还 `Core`、retire 推进). 此时 `vmm-main` 必须留在循环里继续服务它们, 否则等待图成环 (C1, LC §7.2 负例 a). `Pausing` 与 `Stopping` 属于这一类, 没有选择.
- **同步执行**: 操作只依赖宿主内核 (文件、mmap、ioctl), 且最坏耗时有界、远小于停机预算 (P7). 期间到达的信号与请求只是推迟, 不丢失. 建机 (实测 11-17 ms)、Stage 2 的 `KVM_GET_CLOCK` 与 PIT 停表属于这一类.
- **重新评估的触发条件**: 出现耗时可达秒级或可能无限挂起的宿主操作时, 再为它引入任务与对应的 `Busy` 状态. 已知候选: 大内存预分配或 hugetlb 预留、VFIO DMA 映射、快照内存读写、打开可能挂起的存储 (如 NFS). Step 2 中没有这类操作.

### 4.2 机制

- **M1 决策返回效果**: 顶层决策 `on_input(state, input) -> (state, Vec<Effect>)` (或 `ControlFlow` 变体), 外壳按顺序执行 `Effect` (回复、写 `RunTarget`、kick、记日志、建机). 与 `lifecycle::step` 同构. 目的是让决策可以脱离 KVM 测试, 并与规约动作一一对应, 不是为了异步.
- **M2 输入源用类型表达开关**: 接收端放进 `Option`, 关闭后置 `None`, 去掉 `requests_open`/`signals_open`/`reports_open`.
- **M3 截止时间作为状态数据**: 会改变状态的截止时间 (停机超时) 记在纯状态里, 循环 `sleep_until`, 到期作为 `Input::Deadline` 送入. 决策层只从输入拿到当前时间, 不读时钟. 只影响答复的截止时间 (暂停的等待者) 归外壳的 `PauseWaiters`, 不进入决策层 (2026-12-21 修订, 见 §8).
- **M4 准入与分发是同一张表**: 不单设 `admit` 函数, `Vmm::on_request` 是对 (状态, 请求) 的一个穷举 match, 每一格要么给出转移, 要么给出拒绝. 新增状态或请求时, 未决定准入就无法编译, 也不可能出现 "准入了却没有转移". 拒绝只产生一个 `Effect::Reject`, 状态不变 (C13).
- **M5 确定性测试**: 决策层不碰 KVM, 用脚本化的输入序列测试 (对应 LC 的 C 系列与 lifecycle-research L1-L7); `QuiesceAndStop.tla` 的每个动作在 T1 的 README 中对应到一个 `Input` 或 `Effect`.
- **小改动**: `KickSignal::install` 与 `HostCapabilities::probe` 移到建机路径, `vmm::start` 只创建线程.
- **不做**: 任务执行器 (见 4.1 与 Q5); "永不阻塞" 的运行时耗时检测 (同步建机会让它每次都报, 等有了任务机制再考虑).

## 5. 规约计划 (T1)

以 LC §7 为准, 补充两点:

1. **分两步建模**: 先只建 `vmm-main` + `N` 个 vCPU + 等待者与超时 (覆盖 C1/C2/C4/C7/C8/C9/C11/C13/C14 与负例 a/c/e/f), 通过后再加 Worker 与 retire (C5/C6/C10/C12 与负例 b/d). 第一步就是 T3 要实现的部分, 可以先解锁实现.
2. **建机不进规约**: 建机同步完成 (§4.1), 规约从 `Running` 开始.

## 6. 探索索引

| 编号 | 问题 | 分支 | 基线 | 验收 | 状态 | 结论 |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| E1 | 规约第一步 (§5 第 1 点) | `explore/quiesce-spec` | `5ad14eb` | §3 T1 中与第一步相关的部分 | 完成: `dbbd479`, `ef4e452` | 采纳, 见 §6.2 |
| E2 | 顶层纯状态的表达: (a) 扩展 `lifecycle::Phase` 枚举, `step` 一个函数; (b) 每个状态一个类型, 转移函数按值消耗 (typestate), 顶层 enum 只做分发 | `explore/vmm-state-{enum,typestate}` | `5ad14eb` | 两种写法各实现 M1-M4, 行为不变; 对比代码量、可读性、与规约的对应难度 | 两者完成: E2a `bc770d2`, E2b `2cd2500` | 采纳 E2b 骨架 + E2a 两点, 见 §6.1 | |

E1 与 E2 可以并行由后台 sub-agent 推进; E2 的两个变体也可以各开一个.

### 6.1 E2 对比 (2026-12-18)

两个分支我都独立复核过: fmt 干净, clippy 只有既有的 `virtio-queue` 警告, `cargo test --workspace` 264 通过 0 失败, KVM 测试确实执行 (vmm 库测试约 4s, 含真实 guest 启动). 行为与基线一致, 两份报告各列了一处不可观察的差异.

**共同点** (两个 agent 独立得出同样的选择, 可以直接采纳):
- 纯层不持有线程、fd、内存; 外壳 `Shell { .., machine: Option<RunningMachine> }`, `RunningMachine` 只剩资源.
- `ReplyToken` 按值进入 `Effect`, 纯层只搬运不发送; "恰好一次" 靠移动语义 + debug 下未回复即 panic, 再加 "每个状态 × 每个请求" 的穷举测试.
- 停机截止时间放进 `Stopping { deadline }`, 外壳 `sleep_until(state.deadline())` 后送 `Input::Deadline`, 纯层用传入的 `now` 判断, 提前醒来无副作用.
- 建机同步; `KickSignal`/`HostCapabilities` 移进建机路径, `vmm::start` 只创建线程.
- 共同的别扭处: `Option<RunningMachine>` 与纯状态的对应只靠 `expect`; `admit` 与分发两处 match 的一致性只靠测试; 状态一旦持有等待者 token 就失去 `Clone`/`Eq`.

**差异**:

| 方面 | E2a 单一 enum | E2b typestate |
| :--- | :--- | :--- |
| 形状 | `step(VmmState, now, Input) -> Step { Continue(VmmState, effects) \| Exit(effects, Finished) }`, 旧 `lifecycle::stopping` 并入 | 每个状态一个类型, 转移是按值消耗的方法, 返回每个转移专属的后继枚举 (`Halt`/`Started`/`Launched`); 顶层 `Vmm::on_input` 只分发 |
| 非测试代码 | `vmm_state.rs` 528 行 + 外壳 271 行 | `vmm.rs` 387 + `configuring.rs` 123 + `effect.rs` 62 + `stopping.rs` 226 行 + 外壳 295 行 |
| 建机结果回流 | `StartVm` 产生 `Effect::Launch`, 外壳立即送回 `Input::Launched`; 需要一个 `unreachable!` 排除 "非 Configuring 收到 Launched" | `Configuring::start` 返回 `Launch` (不是状态), 只有 `finish` 一个方法; "没有 `Busy(Launching)`" 由类型保证, 无 `unreachable!` |
| vCPU 慢路径 | 进入纯层: `MachineInput::SlowExit { stop, reply }`, 回复作为 `MachineEffect::CompleteSlowExit` 排在 `ExitAll` 之后 | 留在外壳: 外壳先仿真并执行决策效果, 再回复 vCPU |
| 样板 | 少; `Step::then` 一个辅助 | 约 70 行 `From` 把各后继枚举转成 `Next`; 返回形状不统一 (有的返回裸状态, 有的返回 `Step`) |
| 对 `Pausing` 的预期 | 加两个变体和若干 match 分支; `step` 随 "状态 × 输入" 增长 | 加 `Pausing`/`Paused` 类型; `Pausing::stop` 等方法在签名上强制消耗全部等待者; 不能接受的请求干脆没有方法 |
| 对应 TLA+ | `step` 的每个分支就是一个动作, 一张表 | 每个方法是一个动作, 守卫是接收者类型; 顶层分发对应 `Next` 的析取 |

**我的建议**: 以 E2b 的 typestate 为骨架 (符合 `AGENTS.md` "时序约束编码进签名", 且 `Pausing` 中 "等待者必须全部回复" 这类 C9/C14 约束能落到方法签名上), 吸收 E2a 的两点:
1. 后继类型统一: 转移方法直接返回顶层的 `Step` (或少量必要的后继枚举), 去掉大部分 `From` 样板与不统一的返回形状;
2. 慢路径回复进入纯层 (`CompleteSlowExit` 效果), 使 "先发 `Exit` 再回复 vCPU" 成为决策层可测的顺序, 也与规约中 vmm-main 应答慢路径的动作直接对应.

若你更看重代码量与单表可读性, 选 E2a 并引入 E2b 的 `Launch` 类型同样可行.

### 6.2 E1 结果 (2026-12-18)

已复核: 通读规约, 重跑全部 11 个配置 (约 4 分钟), 结果与报告一致; 另用 TLC `-coverage` 确认 `Safety.cfg` 中每个协议动作都执行过, 不是因为动作走不到而通过.

- **正例 3 个全部通过** (N = 2 vCPU, 2 个 `Pause` 等待者, 1,674,402 个状态): 安全性 C1-C4、C7-C9、C11、C13、C14 (C3、C4、C14 只含 vCPU 部分) 与活性 (a)(b)(c). 去掉停机定时器的公平性后, `Stopping` 仍能靠 `AllExited` 结束.
- **负例 8 个全部给出预期反例**, 含 LC §7.2 的 (a)(c)(e)(f). 额外的 `NegNoEpoch` 说明 `park_epoch` 是正确性所必需: 中止后立刻再次暂停时, 上一轮迟到的 `Parked` 会被算进新一轮.
- **证明力的边界**: C11、C13 和 C9 中非 `Pause` 请求的部分, 在正例中由动作的写法直接成立, 规约只是把约定写明并能识别违反者. 代码是否遵守, 要靠 T3 的决策层测试.

规约发现的 8 处 LC 歧义或遗漏, 以及处理 (2026-12-19 同意, 已改入 LC):

| 编号 | 问题 | 建议 |
| :--- | :--- | :--- |
| S1 | Stage 2 让各 vCPU 采集 TSC, 会使 `vmm-main` 等待 vCPU, 违反 C1 | vCPU 停靠时采集并随 `Parked` 上报; 细节归时钟专题, Step 2 不做 |
| S2 | 状态不匹配的请求如何回复 | `Paused` 中 `PauseVm`、`Running` 中 `ResumeVm` 回 `Ok` (幂等, 便于重试); `Stopping` 中回 `ShuttingDown`; `Configuring` 中回 `InvalidState` |
| S3 | `Busy(Resuming)` 没有任何需要等待的步骤 | 删掉该状态, `Resume` 是一次原子转移 |
| S4 | 抢占时对等待慢路径应答的 vCPU 是否给特殊应答 | 不给, 照常服务, 与现有代码一致, 已证明收敛 |
| S5 | 停靠中的 vCPU 看到更新的 `Park(e')` 后做什么 | 直接按新目标再次上报并停靠 |
| S6 | epoch 由谁检查 | 两侧都检查: vCPU 等到目标不等于自己的 `Park(e)`, `vmm-main` 只计当前 epoch |
| S7 | **实现隐患**: 某 vCPU 的 `Started { kicker }` 还没处理时就开始 `Pausing`, 对它的 kick 发不出去; 若它停在内核中 (如 `HLT`), `Pausing` 无法完成 | 已对照 `machine/run.rs:181-186` 确认: 现在只在 `Stopping` 时补 kick. T3 改为目标不是 `Run` 就补 kick, 并加测试 |
| S8 | 缺少 "已上报 guest 退出, 等待 `Exit`" 的 vCPU 状态 | LC 补上 `Held` |

## 7. 待决问题

### Q5 任务执行器 (待细化, 不阻塞 Step 2)

按 §4.1, Step 2 没有需要异步执行的操作, Q5 可以等第一个触发条件出现时再定. 候选:

| 方案 | 优点 | 问题 |
| :--- | :--- | :--- |
| A. tokio `spawn_blocking` | 不需要新代码; `JoinHandle` 是 future, 直接进 `select!`; 任务 panic 变成 `JoinError`, 不会带走 `vmm-main` | 运行时析构会**无限等待**未完成的阻塞任务 (tokio 1.54 `runtime/runtime.rs:39-44`), 而 `vmm-main` 现在用 `#[tokio::main(flavor = "local")]`, 任务卡住时 `vmm-main` 退不出; 须改为手动构建运行时并以 `shutdown_background` 结束. 阻塞池线程在 `vmm-main` 中按需创建并空闲保留 10s, 与将来给 `vmm-main` 装 seccomp (禁 `clone`, lifecycle-survey Q8) 冲突 |
| B. 每个任务一个 `std` 线程 + oneshot | 线程名可控; 进程退出时直接被回收, 不会卡住 `vmm-main` | 要自己写 panic 捕获与结果回传 (约 20 行); seccomp 问题同 A |
| C. 启动时创建的专用 spawner 线程 | 与 seccomp 兼容 (线程在装 seccomp 前创建) | 代码最多; 任务串行 |

你的意见 (2026-12-18): 例如读内核到内存可以委托给后台线程. 这可以作为第一个任务的候选 (也能与 KVM 初始化重叠, 见 `docs/drafts/memory-research.md:18`), Step 2 不做.

倾向: 第一次需要时用 A, 同时改为手动构建运行时; 装 seccomp 时换 C, 接口 (提交任务, 结果作为 `Input` 回到循环) 不变.

## 8. 决策记录

| 日期 | 编号 | 决定 |
| :--- | :--- | :--- |
| 2026-12-18 | Q1 | 本文为 `docs/drafts/step2.md`; Step 2 结束后内容并入 `docs/lifecycle.md` 与规约 README, 本文删除 |
| 2026-12-18 | Q2 | API 命名 `PauseVm`/`ResumeVm` |
| 2026-12-18 | Q3 | `PressPowerButton` 不放进 Step 2 |
| 2026-12-18 | Q4 | Step 2 不做时钟修正, 恢复后 guest 看到时间跳变; `Paused` 预留时间锚点字段, 等时钟专题拍板 |
| 2026-12-18 | Q6 | `vmm-main` panic 视为进程级致命: 记日志后以非零码退出, 不在其它线程接管 |
| 2026-12-18 | Q7 | 探索结论在 `main` 上重新整理后提交, 不合并探索分支 |
| 2026-12-18 | 建机 | 建机保持同步, 不引入 `Busy(Launching)`; `Busy` 只用于推进依赖其它执行体的操作 (§4.1) |
| 2026-12-19 | E1 | 规约第一步合入 `main`; S1-S8 按 §6.2 处理 |
| 2026-12-19 | E2 | 以 typestate 为骨架, 统一返回 `Step`, 慢路径回复进入纯层; 在主工作区的分支 `vmm-main-typestate` 上实现 |
| 2026-12-21 | slow exit | 采纳 `slow-exit.md` §6: 设备状态仍由 `vmm-main` 独占, vCPU 经通道转发; C1 扩大到日志/控制台线程与外部进程. 以后推荐用户减少使用 `ttyS0` (`console.md` §2.2) |
| 2026-12-21 | T3 错误类型 | `ApiErrorKind` 新增 `Busy`, `TimedOut`, `Aborted`; 暂停被关机打断时回 `ShuttingDown` |
| 2026-12-21 | T3 PIT | 暂停时不停 PIT, 与时钟修正一起留给时钟专题; 做快照前必须解决 |
| 2026-12-21 | T3 等待者 | 暂停的等待者从 `Pausing` 移到外壳的 `PauseWaiters`: 答复由转移后的状态决定, 外壳在每次转移后统一 `settle`. 换来 `Vmm` 仍是可复制、可比较的纯数据, C11 由结构保证. 只适合结果能从状态看出的等待, 不做成通用框架; 自带结果的操作 (如快照) 另行设计 |
| 2026-12-21 | 何时答复 | 答复成功时, 请求要的状态已经成立, 或者已经不可撤销. `PauseVm` 要等到 `Paused`, 因为 `Pausing` 还可能被中止; `PowerOffVm`/`ShutdownVmm` 在进入 `Stopping` (或 VMM 直接退出) 时答复, 完成与否以进程退出为准. 若以后 VMM 在 `PowerOffVm` 之后继续存活, `PowerOffVm` 改为等停机完成再答复 |
| 2026-12-21 | T3 验证 | 第 2 步加穷举测试: 2 个 vCPU, 限定步数内跑遍输入顺序, 每步检查 C4, C9, C11, C13, C14 |

## 9. 进展

- 2026-12-18: 起草本文, 待审. P0、P1 完成.
- 2026-12-18: 第一轮审阅: Q1-Q4、Q6、Q7 已决; 建机保持同步 (§4.1); Q5 改为不阻塞 Step 2 的待细化项.
- 2026-12-18: 修复并提交 §10 的建机 bug; 启动 E1、E2a、E2b 三个后台探索.
- 2026-12-18: E1、E2a、E2b 全部完成并复核.
- 2026-12-19: 第二轮审阅: E1、S1-S8、E2 已决; 规约合入 `main`, 开始实现 T2.
- 2026-12-20: T2 在分支 `vmm-main-typestate` 上实现, 审过并合入 `main`. 与 §6.1 的建议相比又多做了两处简化: 准入与分发合并 (M4); `Launch` 作为 `Next` 的一种, 所有转移统一返回 `Step`.
- 2026-12-21: 收尾 T3 之前的旁支问题: 控制台与日志不再阻塞 `vmm-main`, FADT 声明没有 RTC, 采纳 `slow-exit.md` 的建议 (§8, §10). 下一步 T3.
- 2026-12-21: T3 分三步: (1) vCPU 侧停靠, (2) 决策层与 API, (3) 端到端测试. 第 1 步在分支 `pause-resume` 上实现, 待审. 补 kick (S7) 移到 `RunningMachine`, 对任何非 `Run` 目标生效, 因此决策层不再需要 `Started` 与 `Effect::Kick`.
- 2026-12-21: Kani 证明合入 `main`; T3 第 1 步已提交. 第 2 步审过并合入 `main`: `Pausing`/`Paused` 两个状态类型, API `PauseVm`/`ResumeVm`, 三种新错误 (`Busy` 与 `Aborted` 对应 HTTP 409, `TimedOut` 对应 504), 以及在真实决策层代码上的穷举测试. 审阅后把等待者移到外壳 (§8), 穷举的状态从约 8.7 万个降到约 2.5 万个, 耗时不到 1 秒; 答复规则与到期顺序由 `pause_waiters.rs` 的测试覆盖. 状态变化与暂停超时记日志. 下一步: 第 3 步端到端测试.
- 2026-12-21: T3 第 3 步审过并合入 `main`: `tests/vmm_lifecycle.rs` 新增 4 个端到端测试 (运行中暂停与恢复并在暂停后收到 SIGTERM、`ResumeVm` 中止、暂停中拒绝 `PowerOffVm`、SIGTERM 抢占暂停). 后三个用 `ptrace` 停住一个 vCPU 线程, 使暂停停在半途; 不允许 `ptrace` 的环境中跳过.
- 2026-12-21: 新增 `make check`: 汇总快速检查, 并让缺少内核、KVM 或 `ptrace` 权限的测试失败而不是跳过.
- 2026-12-21: T4 审过并合入 `main`: `docs/lifecycle.md` 按 LC §8 修订, 新增执行体 (§2.3)、何时答复 (§3.5)、`Owner::drop` 的边界 (§4.4) 与实现状态 (§5); LC 中已并入的部分改为引用, 章节编号不变.
- 2026-12-21: 修复 `StartVm` 的答复, 审过并合入 `main`: 只有部分 vCPU 线程创建成功时答复 `internal`, 不再答复成功.

## 10. 旁支问题

- **guest 内存超过约 3 GiB 时建机失败** (与 Step 2 无关, 测建机耗时时发现): `crates/vmm/src/machine/build.rs:77` 用 `spec.mem_size()` 作为 `HostMemory::new` 的 GPA 上限, 但内存跨过 32 位 MMIO 空洞后最高 GPA 超过内存大小. 实测 3072 MiB 可以启动, 3584 MiB 报 `exceeds reservation limit 0xe0000000`. 已修 (`e413536`): 改为用内存布局中最高区域的结束地址, 加了回归测试 `host_memory_reaches_ram_relocated_above_4_gib` (旧代码下失败); 实测 3.5 / 4 / 16 / 64 GiB 都能启动, guest 报告的可用内存与配置一致. 后续: 内存布局与体系结构和机型都相关, 需要一个专门的模块负责 (你的意见, 2026-12-18), 不在 Step 2.
- **stdout 无人读时 `vmm-main` 永久阻塞** (用户发现, 2026-12-20): 串口在 `vmm-main` 上同步写 stdout, 管道写满后连 SIGTERM 与停机期限都不起作用, 违反 LC 的 "`vmm-main` 永不阻塞". 已改为由 `console` 线程写出, 见 `console.md` §2.1.
- **日志同类隐患** (2026-12-21 复现, 已修): stderr 无人读且日志队列满时, `UpdateLogger` 会阻塞 `vmm-main`, 进程退出前的 `FlushGuard` 会阻塞 `main`. 现在配置消息总能入队而不等待日志线程, 所以更新成功表示 "已排队", 不是 "已生效"; 退出前的刷新最多等 1 秒.
- **stderr 无人读时仍会卡住的两处** (不修, 你的决定, 2026-12-21): `main` 返回错误时由 Rust 运行时打印, 以及崩溃处理直接写 stderr. 读取 stderr 是启动方的责任, 我们只保证它不影响 VM 的运行.
