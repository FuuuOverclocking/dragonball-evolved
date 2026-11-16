重新调研 AMD Zen 6 的 AVIC 与 SVM PML 支持, 更新 docs/amd.avic.md 和 docs/amd.pml.md.
只用 Linux, QEMU, AMD APM 作为来源, 不要结合本项目的代码或文档.
现有文档是上次的基线 (Linux v7.4-rc3 aebb72744, kvm-x86/next cbe54fc3462, QEMU e9fa1f66f, APM 24593 Rev 3.46).
这次重点找增量: 写明新基线, 并标出相对上次新增或变化的内容.

## 1. 更新参考仓库 (.references 是浅克隆)

- `--shallow-since` 会把整个仓库的历史边界设成给定日期, 既可能加深也可能截短.
  所有 fetch 必须用同一个最早日期, 否则后一次 fetch 会截掉前一次拉到的历史:
  ```bash
  S=2024-01-01
  git -C .references/linux fetch --shallow-since=$S origin master
  git -C .references/linux fetch --shallow-since=$S kvm-x86 next   # 上次已 remote add kvm-x86 https://github.com/kvm-x86/linux.git
  git -C .references/qemu  fetch --shallow-since=$S origin master
  git -C .references/linux merge --ff-only origin/master
  git -C .references/qemu  merge --ff-only origin/master
  ```
- 拉 tag 时不要用 `refs/tags/v6.1*` 这种通配: 它会匹配 2022 年的 v6.1, 把大量旧历史拉下来.
  先用 `git ls-remote --tags origin` 筛出精确 tag 名, 再用 `--no-tags` 逐个 fetch.
- 更新后验证: `git log --format=%cs HEAD | sort | head -1` 应为 $S 附近,
  `git rev-list --count HEAD..kvm-x86/next` 统计 next 中尚未进入主线的提交数.
- 判断某个提交最早进入哪个版本:
  `git tag --contains <c> | grep -E '^v[0-9.]+(-rc1)?$' | sort -V | head -1`.

## 2. APM Vol.2 (24593)

- docs.amd.com 的下载 documentId 绑定修订版. 先查最新修订版的 id:
  ```bash
  curl -s -X POST -H 'Content-Type: application/json' \
    https://docs.amd.com/api/khub/documents/search -d '{"query":"24593"}'
  ```
  取 title 为 "...Volume 2: System Programming (PUB) (24593pub)" 的 documentId, 下载
  `https://docs.amd.com/api/khub/documents/<id>/content`. 如有新版, 同时更新 scripts/setup-references.sh 中的 id.
- 重新生成 .references/specs-pdf-to-txt/amd-apm-vol2.txt (与脚本中 pdf_to_txt 相同的 awk, 每行前缀页号).
  specs-pdf-to-txt 目录已存在, 重跑脚本会跳过这一步, 需要手动生成.
- 先看 Revision History (文本前约 40 页) 有没有新增的 SVM/AVIC/PML 条目, 再看 §15.25.16 (PML), §15.29 (AVIC/x2AVIC),
  附录 B (VMCB 布局), 附录 C (exit code), 以及 CPUID Fn8000_000A 的新位.

## 3. Linux 检查清单

- 新提交: `git log --no-merges <上次基线>..HEAD` 和 `HEAD..kvm-x86/next`, 限定路径
  arch/x86/kvm/svm, arch/x86/kvm/x86.[ch], arch/x86/include/asm/{svm.h,cpufeatures.h},
  arch/x86/kernel/cpu/{scattered.c,amd.c}, drivers/iommu/amd; 再加 `-i --grep='avic|pml|zen'`.
- 用 `-S` 和 `-G` 搜特性位与常量: X86_FEATURE_PML, X86_FEATURE_X2AVIC_EXT, X86_FEATURE_ZEN6,
  SVM_MISC_ENABLE_PML, X2AVIC_4K_MAX_PHYSICAL_ID, AVIC_PHYSICAL_MAX_INDEX_MASK.
- 已知的系列 (用于对照是否有后续):
  - PML: message-id 20260907063906.1964557-*-nikunj@amd.com, v7.4-rc1;
    后续修复 bdd05706f14 (shutdown 拦截时只清 save area), 上次还在 next 中.
  - x2AVIC 4K: lore id *.1757009416.git.naveen@kernel.org, v6.19.
  - AVIC 默认开启: lore id 20250919215934.1590410-*-seanjc@google.com, v6.18.
- 重点核对这几处是否变化:
  - avic_want_avic_enabled() 中默认开启的判定条件;
  - avic_hardware_setup() 中 x2avic_max_physical_id 的选择;
  - amd.c 中 family 0x1A 对应 ZEN6 的型号范围;
  - cpuid.c 中 0x8000000A 的 ECX 是否仍固定为 0 (即是否开始向 L1 暴露 PML 或 x2AVIC_EXT);
  - nested.c 中 PML 的处理.
- 找 commit 中首次明确提到 "Zen 6", "Venice" 或具体 family/model 的地方 (上次没有任何来源把这两个特性和 Zen 6 关联).

## 4. QEMU 检查清单

- target/i386/cpu.c:
  - 是否新增 Zen 6 / EPYC-Venice 之类的 CPU model (上次最新是 EPYC-Turin);
  - FEAT_SVM 是否开始覆盖 0x8000000A ECX, 或新增 x2avic / pml 位名.
- hw/i386/pc_q35.c 中 max_cpus 的取值, 以及 x86-common.c 对 APIC ID 超过 255 的约束.
- `git log <上次基线>..HEAD -i -E --grep='venice|zen ?6|x2avic|avic|8000000a'`.

## 5. 可选

- 检索 lore.kernel.org/kvm 上未合入的系列 (例如向 L1 暴露 PML, Secure AVIC, QEMU 的 Zen 6 CPU model), 用 `b4 am <msgid>` 拉下来阅读.
