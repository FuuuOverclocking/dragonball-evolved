# Q5 撤销 (retire) 协议 TLA+ 规约与 TLC 检查记录

> 规约文件: `docs/specs/q5/Q5Retire.tla`. 对应生产实现: `crates/memory/src/{retire.rs,qsbr.rs,lease.rs,view.rs}`.

## 1. 模型与实现的对应关系

### 变量映射

| TLA+ 变量 | 含义 | 对应概念 |
| :--- | :--- | :--- |
| `ver`, `views` | 当前已发布视图版本号与各版本包含的已插入块集合 | 含区域表与块位图的不可变视图快照 (`ViewSnapshot`) |
| `rs` | 每个读者的在线/离线态 (`"online"` / `"offline"`) | QSBR 在线/离线标记 (`KVM_RUN`、阻塞 `epoll`/`io_uring` 离线) |
| `snap` | 在线读者于最近一次静止点加载的视图版本 | QSBR 每线程纪元 (epoch) |
| `checked` | 读者按 `snap` 校验通过、正准备访问的块 (或 `None`) | TOCTOU 短临界区 (Time-of-Check 到 Time-of-Use) |
| `lease` | 读者持有的长寿命租约目标块 (或 `None`) | 细粒度区域/块租约 (在途 `io_uring`、ring 缓存、IOMMU 导出) |
| `bs` | 块状态 (`"Published"` / `"Retiring"` / `"Discarded"`) | retire 状态机 (`Quiesced` 在动作守卫 `Barrier(b)` 中直接合入 `CommitDiscard`) |
| `gpTarget` | 首次排除该块的视图版本号 | 宽限期目标纪元 (`GracePassed` 判定条件) |
| `proj` | 外部投影状态 (`"mapped"` / `"revoked"`) | 外部投影 (KVM memslot、VFIO/IOMMUFD、vhost-user) |
| `data` | 块后备内容 (`"valid"` / `"zero"`) | 提交点前内容完好、打洞后清零 |
| `acked` | 是否已向 guest 应答拔出完成 | 协议应答与 I4 顺序 |
| `drainSeen` | 外壳是否已采样并签发 `LeasesDrained` 证明 (仅分步观察变体使用) | `observe_leases_drained` 证明签发状态 |

### 动作映射

- **读者侧**:
  - `GoOnline(r)` / `GoOffline(r)`: 线程退出 `KVM_RUN` 或阻塞等待后回到在线态 (加载最新 `ver`), 以及在无未闭短临界区时进入离线态 (允许带着在途 `lease` 离线).
  - `Quiescent(r)`: 在线读者在事件循环边界经过静止点, 刷新 `snap[r] = ver`.
  - `Check(r, b)` / `Write(r)`: 短临界区内的位图校验与实际访存.
  - `AcquireLease(r, b)` / `ReleaseLease(r)`: 在短临界区内为长寿命操作获取细粒度租约, 以及异步完成后的释放 (可在离线时发生).
- **写者侧 (单线程控制面)**:
  - `BeginRetire(b)`: 发布不含 `b` 的新视图 `ver + 1`, 记下 `gpTarget[b] = ver + 1`, `bs[b]` 进入 `"Retiring"`.
  - `RevokeProj(b)`: 撤销 `b` 的外部投影 (`proj[b] = "revoked"`).
  - `ObserveDrained(b)`: 仅在分步观察变体 (`QSBRLeaseEarlyObs` / `QSBRLeaseOrderedObs`) 启用, 外壳在 `LeasesDrained(b)` 成立时签发证明 (`drainSeen[b] = TRUE`); `QSBRLeaseEarlyObs` 允许在宽限期结束前观察, `QSBRLeaseOrderedObs` 要求先满足 `GracePassed(b)`.
  - `CommitDiscard(b)`: 在 `Barrier(b)` 满足后越过提交点, 置 `bs[b] = "Discarded"`、`data[b] = "zero"` (分步观察变体仅凭 `GracePassed(b) /\ drainSeen[b]` 提交, 不再重新检查 `LeasesDrained(b)`).
  - `ReplyGuest(b)`: 提交点之后向 guest 确认拔出 (`acked[b] = TRUE`).
  - `Rollback(b)`: 提交点之前 (`AllowRollback = TRUE`) 无损撤销 retire, 重新发布含 `b` 的视图并恢复投影.
  - `Plug(b)`: 已拔出并确认的块被重新插入.

### 性质映射

| TLA+ 性质 | 对应不变量 | 说明 |
| :--- | :--- | :--- |
| `R1_NoReachAfterCommit` | **R1** 与 **I3** | `bs[b] = "Discarded" => ~Reachable(b)`. 当 discard 代表 `munmap` 时, 禁止任何在线快照、短临界区、租约或外部投影到达已释放块, 故 I3 与 R1 共用同一谓词 |
| `I4_AckOrder` | **I4** | `acked[b]` 成立必有 `bs[b] = "Discarded"` 且不可达 |
| `I7_NoDiscardWhilePinned` | **I7** | 提交丢页/释放时外部投影必已撤销且无任何活跃租约指向该块 |
| `R2_IntactBeforeCommit` + `PublishedConsistent` | **R2** | 提交点之前 `data[b]` 始终为 `"valid"`, 回滚后恢复视图与投影一致性 |
| `R3_RetireCompletes` | **R3** | 在强/弱公平性假设 (`Fairness`) 及 `AllowRollback = FALSE` 下, 每个 `"Retiring"` 最终抵达 `"Discarded"` |

## 2. 建模简化

- **单外部投影**: 将 KVM、VFIO/IOMMUFD、vhost-user 合并为单一 `proj[b]` (因为三者并行撤销且交集汇合, 单投影已捕捉同步撤销与交错关系).
- **每读者至多 1 个租约**: `lease[r] \in Blocks \cup {None}` (足以覆盖跨读者、跨块、离线持租约的交错).
- **有界视图版本**: `MaxVer = 4`, 保证状态空间有限且在秒级穷尽; 足够覆盖单块/双块交错、回滚后重拔、拔出后重插 (`Plug`) 等多轮版本演进.
- **同步原子投影撤销**: `RevokeProj(b)` 建模为原子步, 对应 KVM `delete_memslot` 与 VFIO `UNMAP_DMA` 的同步返回语义 (及 vhost-user 收到 `REPLY_ACK` 的确认点).
- **原 5 个配置的原子屏障求值**: `QSBRLease` 与 `Liveness` 在 `CommitDiscard(b)` 的同一原子步内同时求值 `GracePassed(b) /\ LeasesDrained(b)`, 掩盖了外壳层把两个证明分开签发时的时序风险; 2026-12-08 新增的 `SplitEarly` / `SplitOrdered` / `LivenessOrdered` 三个配置通过 `ObserveDrained(b)` 与 `drainSeen` 显式建模了分步签发行为.
- **规模**: `Readers = {r1, r2}`, `Blocks = {b1, b2}`.

## 3. 运行方法

需要 Java 11+ (实测 OpenJDK `21.0.13.1`) 与 `tla2tools.jar` (默认读取 `$HOME/.local/lib/tla2tools.jar`, 可通过 `TLA2TOOLS` 环境变量覆盖):

```bash
cd docs/specs/q5
TLA2TOOLS=/path/to/tla2tools.jar ./run.sh
```

各配置完整日志输出在 `docs/specs/q5/out/<配置名>.log` (已由 `.gitignore` 忽略).

## 4. 检查结果

- **工具版本**: `TLC2 Version 2.19 of 08 August 2024 (rev: 5a47802)`, OpenJDK `21.0.13.1`, Linux `7.0.0-44-generic` x86_64.

| 配置 | Variant / 参数 | 结果 | 不同状态数 / 生成状态数 | 耗时 |
| :--- | :--- | :--- | :--- | :--- |
| `NoBarrier.cfg` | `NoBarrier`, `LongLived=FALSE`, `AllowRollback=TRUE` | 违反 `R1_NoReachAfterCommit` (符合预期) | 1,179 / 2,190 | 00s |
| `QSBR.cfg` | `QSBR`, `LongLived=FALSE`, `AllowRollback=TRUE` | 无错通过 (`No error has been found`) | 19,734 / 89,695 | 01s |
| `QSBRWithLongLived.cfg` | `QSBR`, `LongLived=TRUE`, `AllowRollback=TRUE` | 违反 `R1_NoReachAfterCommit` (符合预期) | 2,315 / 4,547 | 00s |
| `QSBRLease.cfg` | `QSBRLease`, `LongLived=TRUE`, `AllowRollback=TRUE` | 无错通过 (`No error has been found`) | 141,966 / 852,787 | 01s |
| `Liveness.cfg` | `QSBRLease`, `LongLived=TRUE`, `AllowRollback=FALSE` (`MaxVer=4`) | 无错通过 (`No error has been found`) | 67,892 / 371,357 | 13s |
| `SplitEarly.cfg` | `QSBRLeaseEarlyObs`, `LongLived=TRUE`, `AllowRollback=TRUE` | 违反 `R1_NoReachAfterCommit` (符合预期) | 13,870 / 37,572 | 00s |
| `SplitOrdered.cfg` | `QSBRLeaseOrderedObs`, `LongLived=TRUE`, `AllowRollback=TRUE` | 无错通过 (`No error has been found`) | 166,126 / 1,011,531 | 01s |
| `LivenessOrdered.cfg` | `QSBRLeaseOrderedObs`, `LongLived=TRUE`, `AllowRollback=FALSE` (`MaxVer=4`) | 无错通过 (`No error has been found`) | 86,436 / 483,689 | 31s |

### 反例轨迹摘要

1. **`NoBarrier.cfg` (6 步, 违反 `R1_NoReachAfterCommit` — TOCTOU 旧位图写穿已打洞块)**:
   1. `Init`: `ver = 0`, `views[0] = {b1, b2}`, `r1`/`r2` 均离线, `b1`/`b2` 均处于 `Published` 与 `mapped`.
   2. `GoOnline(r1)`: `r1` 上线并加载 `snap[r1] = 0`.
   3. `Check(r1, b1)`: `r1` 按 `views[0]` 校验 `b1` 有效, 进入短临界区 (`checked[r1] = b1`, 即将写入).
   4. `BeginRetire(b1)`: 控制面发布 `ver = 1` (`views[1] = {b2}`), `bs[b1] = "Retiring"`, `gpTarget[b1] = 1`.
   5. `RevokeProj(b1)`: 撤销 `b1` 的外部投影 (`proj[b1] = "revoked"`).
   6. `CommitDiscard(b1)`: 无宽限期屏障, 直接提交打洞 (`bs[b1] = "Discarded"`, `data[b1] = "zero"`). 此时 `r1` 仍在线持旧视图 `snap[r1] = 0` 且 `checked[r1] = b1`, `Reachable(b1)` 为真, 违反 `R1_NoReachAfterCommit`.

2. **`QSBRWithLongLived.cfg` (7 步, 违反 `R1_NoReachAfterCommit` — 仅 QSBR 无法守住跨离线态的长寿命租约)**:
   1. `Init`: `ver = 0`, `views[0] = {b1, b2}`, `r1`/`r2` 均离线.
   2. `GoOnline(r1)`: `r1` 上线并加载 `snap[r1] = 0`.
   3. `AcquireLease(r1, b1)`: `r1` 为长寿命操作 (如在途异步 I/O) 获取租约 (`lease[r1] = b1`).
   4. `GoOffline(r1)`: `r1` 离开短临界区进入离线态 (`rs[r1] = "offline"`), 但异步操作尚未结束, `lease[r1] = b1` 保持有效.
   5. `BeginRetire(b1)`: 控制面发布 `ver = 1` (`views[1] = {b2}`), `bs[b1] = "Retiring"`, `gpTarget[b1] = 1`.
   6. `RevokeProj(b1)`: 撤销 `b1` 外部投影 (`proj[b1] = "revoked"`).
   7. `CommitDiscard(b1)`: 因 `r1`、`r2` 均已离线, `GracePassed(b1)` 立刻成立; 而 `Variant = "QSBR"` 未等待 `LeasesDrained(b1)`, 直接提交打洞 (`bs[b1] = "Discarded"`, `data[b1] = "zero"`), 此时 `lease[r1] = b1` 仍指向已被丢弃的块, 违反 `R1_NoReachAfterCommit` (并同时违反 `I7_NoDiscardWhilePinned`).

3. **`SplitEarly.cfg` (10 步, 违反 `R1_NoReachAfterCommit` — 宽限期结束前过早签发 `LeasesDrained` 证明)**:
   1. `Init`: `ver = 0`, `views[0] = {b1, b2}`, 读者均离线, `drainSeen = FALSE`.
   2. `GoOnline(r1)`: `r1` 上线并加载 `snap[r1] = 0`.
   3. `Check(r1, b1)`: `r1` 按 `views[0]` 进入短临界区 (`checked[r1] = b1`, 此时尚未持租约).
   4. `BeginRetire(b1)`: 控制面发布 `ver = 1` (`views[1] = {b2}`), `bs[b1] = "Retiring"`, `gpTarget[b1] = 1`.
   5. `ObserveDrained(b1)`: 宽限期尚未结束 (`r1` 仍在线持旧视图 `snap[r1] = 0`), 但当前 `lease` 恰好全为 `None`, 外壳过早采样并签发 `LeasesDrained` 证明 (`drainSeen[b1] = TRUE`).
   6. `Write(r1)`: `r1` 退出短临界区 (`checked[r1] = None`, 仍停在旧视图 `snap[r1] = 0`).
   7. `AcquireLease(r1, b1)`: `r1` 依据旧视图 `views[0]` 合法取得长寿命租约 (`lease[r1] = b1`).
   8. `GoOffline(r1)`: `r1` 带着活跃租约下线 (`rs[r1] = "offline"`), 令 `GracePassed(b1)` 成立.
   9. `RevokeProj(b1)`: 撤销 `b1` 外部投影 (`proj[b1] = "revoked"`).
   10. `CommitDiscard(b1)`: `proj[b1] = "revoked"`、`GracePassed(b1)` 与早先签发的 `drainSeen[b1] = TRUE` 同时成立, 直接提交打洞 (`bs[b1] = "Discarded"`, `data[b1] = "zero"`), 而 `lease[r1] = b1` 依然存活, 违反 `R1_NoReachAfterCommit` (并同时违反 `I7_NoDiscardWhilePinned`). 该反例证明: 宽限期结束前观察到的零租约不稳定, 持旧快照的在线读者仍可取得新租约; 必须在 `GracePassed` 之后才允许观察并签发 `LeasesDrained` (`SplitOrdered.cfg` 与 `LivenessOrdered.cfg` 均无错通过).
