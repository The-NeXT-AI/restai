# QuickJS 未修改子树所有权移交（实验）

> **2026-10-23：实验已撤回。** 本页仅保留历史设计、验证与测量记录。当前源码已移除 `javascript-native-input`、`javascript-owned-subtrees` 及对应实现，恢复到这两轮实验之前的代码。历史源码归档和测量数据保留，不能再对当前源码使用文中的实验 feature。


> **2026-10-23 更新：已完成复测。** 原始套件热调用与并发退化；大型 JSON 的部分输出场景有约 25%–30% 局部收益，两个实验 feature 继续默认关闭。详见 [10 月 23 日复测报告](javascript-quickjs-owned-subtrees-retest-2026-10-23.md)。下文保留 10 月 22 日当时的实现/验证与测量延期记录。


日期：2026-10-22（Asia/Shanghai）。**实现与正确性验证已完成；性能验收未完成，没有追平 moejs 的结论，两项新 feature 均不进入默认配置。**

## 本轮完成了什么

1. 在原生惰性输入通路之上，新增 `javascript-owned-subtrees`（依赖 `javascript-native-input`）。私有 Filter 输出不仅能移交完整原根，也能在修改根字段、包装原子树、只返回某个后代时移交已证明未修改的子树。
2. 仍使用现有解码器与 Host visitor 验证 JSON 数值规范化、深度、精确字节预算和 key 顺序。getter/toJSON/Proxy 的读取时机、异常和 null/undefined 回退行为不变。只有当前调用 registry 证明过的对象身份才能生成移交计划；JS 不能通过返回同名字段、对象或数字伪造计划。typed protocol/SDK 输出保持原 Serde 路径。
3. 计划只保存 Rust 路径和 Store lease，没有 JS root、raw pointer 或 unsafe。最多 128 项、合计保守计量 64 KiB；不足时保守解码。计划 lease 保留到最终组装完成，解码/预算失败会释放。
4. JS 根和 call-scoped registry 释放之后，使用 Arc::try_unwrap 判断实际独占性。原 DOM 独占且所选路径互不重叠时，直接移出原 String/Vec 等分配；JS 仍持有源、重复引用或祖先/后代重叠时，只复制选中的子树，而不是先克隆完整输入。
5. 仅在真正遇到宿主子树时建立延迟结构；普通 JS 新建结果直接构造 JSON，不额外保留另一棵中间树。

这是输入/输出复用闭环的一部分，**不是整个调用零拷贝或 O(1)**：公开 Filter 输入 clone、拥有化准备、完整输入验证、输出深度/预算遍历、规范化及隔离调度仍计入实际调用。moejs 的块分配、初始化、原生 helper 和宿主条件也尚未对齐。没有 VM 池、共享可变 intrinsics、增加默认 worker、删预算或修改原始 benchmark 插件/shim。

## 验证：真实运行结果

| 检查 | 结果 |
|---|---|
| owned-subtrees JS 回归（默认 map） | 103 passed / 0 failed / 1 ignored |
| workspace all-features lib/tests（含 preserve_order） | 846 passed / 0 failed / 6 ignored，49 组 |
| 默认 javascript JS 回归 | 94 passed / 0 failed / 1 ignored |
| 仅 native-input JS 回归 | 95 passed / 0 failed / 1 ignored |
| 严格 Clippy、无 JS 构建、共享/WASM 依赖边界、定向 rustfmt | 通过 |
| benchmark_javascript 驱动单测 | 8 passed |
| 最终 release inline / isolated 原始语料 | 各 269 cases / 46 expected throws 通过 |

新增测试不是只比较输出：独占场景直接核对原字符串和数组 buffer 地址不变；JS 保留源时地址不同、修改 Rust 结果不影响 JS。另测只返回后代、读后未改、重复/祖先引用、后续 getter 改动先前读取的 JS 对象、toJSON/原型/Proxy、稀疏数组、深度、精确预算、错误释放、Store 压力、计划 count/byte 上限和跨调用旧输入隔离。普通结果无第二棵中间树也有回归。

C/vendor 源相对上一原生输入阶段逐字节未变，复用了该阶段已通过的 ASan/UBSan、OOM、GC、释放计数、布局及真实 update-bindings 证据；没有声称对子树阶段重新运行了全 Rust sanitizer。未运行完整 test262 或跨平台真机。首次编译的 Deserialize 导入/Option 类型错误保留在 initial-check.log，修复后完整回归通过。

## 为什么没有发布新的性能倍数

原生输入阶段已经实际完成原始三轮 60 组测量和三轮公开 Filter 合成测量，所有结果均保留在相邻 native-host 证据目录。但那批低负载门控失败：1 分钟负载 63.73→225.88；运行快照 CPU idle 0.4%、31G 已用内存、14G compressor。热调用/并发都有明显慢轮和退化，不能挑并发 8 的涨幅当成收益。详见相邻原生输入报告。

本阶段最终构件在不并跑本任务构建/测试的情况下再次等待 120 秒，13 次样本负载为 **43.21–97.43**，没有达到两次间隔 10 秒且一分钟 load<=12 的门槛。因此**没有启动子树移交版本的新计时批次**，没有 paired-final/public-filter-final，也没有新分数。不能把上一阶段分数、历史约 3 倍差距或地址复用单测当成此版本性能。

当前性能验收的外部前提是空闲/独占环境。没有终止其他用户进程、修改机器调度策略或删除慢轮。

## 构件与证据

证据目录：`docs/benchmarks/quickjs-owned-subtrees-2026-10-22/`。613 份最终源码、七份构件（旧默认/native 输入/本轮各两份，加 Go comparator）在最终校验后哈希未变。changes.patch 仅含本阶段七个代码/测试/feature 文件，没有覆盖无关用户修改。

- baseline-source：上一原生输入实验的 611 份源码，用于本阶段增量 patch。
- final-source：本阶段 613 份源码，含两个新增文件。
- comparison-baselines：原始语料拟用“两阶段优化前默认版 vs 本轮组合版 vs Go”，合成组拟用“原生输入版 vs 本轮组合版”隔离输出改动；不能将这两种口径混算。
- corpus-inline/isolated、validation-summary、各回归日志和 freeze-audit：完整验证。
- quiet-gate、measurement-deferred：记录未计时的原因，不伪造空结果。
- 上游固定 `648ef97a3a4cdfbfcc070d4f351e9be6a7a1eb11` 的 557 Git blob 再次验证；不是声称对比最新上游。宿主预算、helper 和冻结 intrinsics 的既有差异仍存在。

## 空闲机器上的复跑

先确认没有本任务构建/测试与计时并跑，再运行同一驱动，使用全新输出目录：

```sh
python3 /Users/jinhuilee/products/restai/scripts/benchmark_javascript_compare.py \
  --before /Users/jinhuilee/products/restai/target/quickjs-native-host-2026-10-22/before-moejs_bench \
  --after /Users/jinhuilee/products/restai/target/quickjs-owned-subtrees-2026-10-22/after-moejs_bench \
  --seconds 2 --rounds 3 --output /Users/jinhuilee/products/restai/target/owned-subtrees-original-retest
python3 /Users/jinhuilee/products/restai/scripts/benchmark_javascript_shared.py \
  --before /Users/jinhuilee/products/restai/target/quickjs-native-host-2026-10-22/after-javascript_shared_bench \
  --after /Users/jinhuilee/products/restai/target/quickjs-owned-subtrees-2026-10-22/after-javascript_shared_bench \
  --seconds 1 --rounds 3 --output /Users/jinhuilee/products/restai/target/owned-subtrees-synthetic-retest
```

原始 benchmark 各 Rust 进程会重新全量验证 269/46；合成组不是原始 moejs 输入且没有 Go comparator。完整目标未完成；后续还需有效计时，视端到端收益决定是否保留/调整策略，然后继续处理引擎分配与冷实例成本，不能先把实验切成默认再宣称达标。
