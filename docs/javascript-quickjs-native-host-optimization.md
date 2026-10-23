# 原生宿主惰性输入：实现、验证与受干扰测试

> **2026-10-23：实验已撤回。** 本页仅保留历史设计、验证与测量记录。当前源码已移除 `javascript-native-input`、`javascript-owned-subtrees` 及对应实现，恢复到这两轮实验之前的代码。历史源码归档和测量数据保留，不能再对当前源码使用文中的实验 feature。


日期：2026-10-22。**未达到 moejs 性能；实验 feature `javascript-native-input` 不进入默认配置。**

## 实现

QuickJS 直接持有 Rust opaque 源及 native 回调，取消每容器 callable JS loader；所有非空 JSON 容器均可成为原生 placeholder，首次需要自有属性时批量转换一层，子容器继续惰性。数组保持 dense 元素表示，不再逐槽 AUTOINIT。读取后复用证明按 64 KiB 上限计量；转换临时缓冲也计入 Store，空间不足使用逐项 own-data 定义，不调用继承 setter。所有成功/异常/OOM 路径均恰好释放 native 源一次。

JSObject=72、JSProperty=16、JSFunctionBytecode=136、JSRuntime=528 字节保持不变；私有 JSHostContainer 从 56 增为 64 字节，由引擎分配器计量。仍保留隔离、默认四个 JS worker、超时和所有预算；runtime 继续 forbid(unsafe_code)，unsafe/C 只在 vendor。没有复制 moejs 实现。

## 本批不能作为稳定性能结论

低负载门控等待 120 秒仍失败，1 分钟负载从 63.73 升至 225.88。运行中的系统快照显示 CPU idle 0.4%，31G 内存已用、14G compressor。全批轮次保留，没有筛选快轮，也没有本任务构建或测试并跑。不能将环境干扰与实现退化分离，尤其不能拿并发 8 的中位数涨幅宣称收益。

以下仅是**受严重干扰的本批观测中位数**，不与历史批次拼接；串行/冷启动为 µs，并发为 calls/s：

| 场景 | 模式 | before | native 实验 | moejs |
|---|---|---:|---:|---:|
| suite/1 | inline | 44.308 | 50.828 | 23.130 |
| suite/1 | isolated | 571.517 | 594.655 | 23.130 |
| parallel/8 | inline | 126,390.784 | 107,206.810 | 222,482.000 |
| parallel/8 | isolated | 10,756.610 | 36,342.595 | 222,482.000 |
| parallel/32 | inline | 63,820.931 | 55,079.843 | 130,225.000 |
| parallel/32 | isolated | 18,259.285 | 13,458.434 | 130,225.000 |
| cold/1 | inline | 1,623.368 | 1,491.271 | 169.317 |
| cold/1 | isolated | 3,866.596 | 4,572.686 | 169.317 |

原始套件 60 组测量，各 Rust 进程先验证 269 cases / 46 expected throws。大型 JSON 公开 Filter 合成测试另存 public-filter-final，含输入 clone、准备、调度和输出拥有化；不是 moejs 原始输入，没有 Go comparator，不据此计算对标倍数。两种 release 模式预验证均通过 269/46。固定上游 648ef97a3a4cdfbfcc070d4f351e9be6a7a1eb11 的 557 Git blob 重新核对通过；这不是“最新 moejs”。宿主/预算/冻结 intrinsics 的既有口径差异继续存在，不是纯引擎测试。

## 验证

- workspace all-features lib/tests：838 passed、0 failed、6 ignored（49 组）。首次端口冲突失败保留，串行测试重跑通过，没有删改 reload 测试。
- 实验 JS：95 passed、0 failed、1 ignored；默认 JS：94 passed、0 failed、1 ignored。
- 严格 Clippy、无 JS 构建、共享依赖/WASM 边界、定向 rustfmt 检查通过。
- C ASan/UBSan 与泄漏断言通过，含 native 源 GC/异常/dense-array/512 OOM 限额点；安全 Rust API 覆盖源释放、panic 不跨 C unwind、低 Store 空间与继承 setter。
- update-bindings 在独立副本实际重新生成并编译；原始生成结果与前后 C 布局归档。
- 611 份源码、五份生产/对照构件计时后复核未变。编译 cfg 和 proof-cap 初期失败、端口冲突、所有慢轮完整保留。未跑完整 test262、跨平台真机或统计显著性检验。

## 下一阶段

输入转换已经改为原生逐层转换，但未修改子树仍通过 Host visitor 重新拥有化。下一步实现私有 Filter 输出的延迟子树移交：仅在证明 JS 未修改、预算/深度/规范化均验证后，且原 Rust DOM 独占时移动子树；JS 仍持有输入、多个输出引用同一子树或祖先/后代重叠时保守复制。此处为计划，不将它计入上述原生输入成绩。

证据目录：docs/benchmarks/quickjs-native-host-2026-10-22/。本阶段 source tar、changes.patch、绑定、sanitizer/回归日志、paired-final、public-filter-final 和 freeze-audit 均独立保存。
