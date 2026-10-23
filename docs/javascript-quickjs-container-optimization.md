# QuickJS 原生容器占位符：实现、反例与对标进展

> 后续输出独占移交阶段见 [输出所有权优化](javascript-output-ownership-optimization.md)；以下为历史阶段，不能冒充后续构件成绩。

日期：2026-10-22（Asia/Shanghai）。**持续目标未完成，不能宣称达到 moejs 性能。** 本轮既落地了原生机制，也测到了无可靠收益/退化；全部结果保留。

## 1. 最终候选实际做了什么

1. 引擎新增 `JS_NewHostLazyContainer`，safe binding 为 `Object::new_host_lazy_container`。大 JSON 仍共享原始不可变 Rust DOM；宽容器最初只持有一个引擎计量、GC 追踪的载荷，不预建全部键/索引槽。首次需要 own properties 时展开一层到既有原生惰性 DATA 槽，子值仍按访问转换，不是 Proxy 或 JS getter。
2. 初版对每个容器都套占位符，增加了窄层的函数/载荷/状态转换开销。最终策略：直接属性/元素数 **>=32** 才延迟展开；窄层直接建立至多31个旧有惰性槽。这里有界的是槽数，不代表长键 Atom 转换无成本。原始大输入探针、完整验证、隔离、deadline/interrupt、VM 堆、host 捕获、result/state 预算都不变；不是针对插件名或 benchmark case 分支。
3. pending 仍是实际 Object/Array。使用原来未用的 GC header bit 和慢空数组/普通对象的空闲 union 区域，不扩大所有对象：本机编译器证明 JSObject **72→72 B**、JSProperty **16→16 B**，shape/prop/weak-ref 偏移不变。普通属性命中的 get/set fast path 不新增 pending 检查，只在已有 exotic 慢路径处理。
4. 原生载荷持有 loader/realm/sticky error，每条 GC 边有对应拥有引用。物化仅转移新建、独占、同种类/原型/数量的 body；拒绝别名、错误结果和重入。prototype detach 时持续 root owner，覆盖 get/set/has/define/delete/keys/descriptors、Array 长度/私有字段/冻结/原型变更和 OOM。原生二进制序列化先处理 pending，不静默输出空壳；既有 AUTOINIT 属性仍受旧的 value-only 限制，不是新增通用 structuredClone。
5. 输出仅在证明宿主数据未修改、并通过 descriptor 检查确认两条内置原型链均没有 toJSON 时，才跳过 toJSON 查找，避免导出未读子树反而触发展开。修改/getter/外层 Proxy/不安全原型均正常执行可观察路径，不能凭对象 identity 跳过。

原生检查实测：未展开的百万长度数组新增引擎分配 **<4 KiB**；这是元数据分配证据，不是整个请求 O(1)。Rust 完整校验、公开输入 clone、map 整理和最终拥有化输出仍可能 O(n)。runtime 的 forbid(unsafe_code) 保留；新增 C/FFI 不等于整个补丁 unsafe-free。

## 2. 为什么未直接宣布第一版成功

统一占位符版共两批六轮；不是最终自适应版。原始套件合并中位数如下。延迟 µs 越低越好；并发 calls/s 越高越好，吞吐倒数不是请求延迟。

| 场景 | 模式 | before | after | 变化 | moejs | 相对 moejs |
|---|---|---:|---:|---:|---:|---:|
| suite/1 | inline | 21.170 | 20.610 | -2.6% | 6.722 | 3.07× 耗时 |
| suite/1 | isolated | 33.836 | 35.640 | +5.3% | 6.722 | 5.30× 耗时 |
| parallel/8 | inline | 169,638.032 | 171,819.738 | +1.3% | 481,408.500 | 35.7% 吞吐 |
| parallel/8 | isolated | 80,529.825 | 80,352.463 | -0.2% | 481,408.500 | 16.7% 吞吐 |
| parallel/32 | inline | 184,177.261 | 190,995.112 | +3.7% | 531,377.500 | 35.9% 吞吐 |
| parallel/32 | isolated | 97,990.235 | 99,350.892 | +1.4% | 531,377.500 | 18.7% 吞吐 |
| cold/1 | inline | 660.498 | 697.872 | +5.7% | 44.468 | 15.69× 耗时 |
| cold/1 | isolated | 710.248 | 696.065 | -2.0% | 44.468 | 15.65× 耗时 |

统一版没有证明广泛收益：例如 isolated 热调用及 inline 冷实例合并中位数变慢，JSON 部分场景也退化。初始三轮的1分钟负载约92–145，确认批约7–29；不能将全部变化归因于代码，也不能反过来把退化全部归咎于环境。代码/构件/两个完整批次在 uniform-container-stage，未用快轮替换慢轮。

## 3. 最终自适应版与固定 moejs

**当前自适应版只有严重争用下的三轮，不能据此验收或声称缩小性能差距。** 起跑时1分钟负载约252；后续预设门控未等到连续两个<=12的起跑样本，因此没有再启动测量。以下仍如实列出该批数据，不隐藏，也不当作稳定性能结论。

| 场景 | 模式 | before | after | 变化 | moejs | 相对 moejs |
|---|---|---:|---:|---:|---:|---:|
| suite/1 | inline | 71.307 | 32.812 | -54.0% | 24.648 | 1.33× 耗时 |
| suite/1 | isolated | 375.832 | 514.203 | +36.8% | 24.648 | 20.86× 耗时 |
| parallel/8 | inline | 68,114.737 | 71,901.552 | +5.6% | 155,160.000 | 46.3% 吞吐 |
| parallel/8 | isolated | 9,494.766 | 10,030.550 | +5.6% | 155,160.000 | 6.5% 吞吐 |
| parallel/32 | inline | 107,309.384 | 100,419.775 | -6.4% | 340,945.000 | 29.5% 吞吐 |
| parallel/32 | isolated | 69,461.998 | 49,107.525 | -29.3% | 340,945.000 | 14.4% 吞吐 |
| cold/1 | inline | 748.235 | 946.547 | +26.5% | 46.613 | 20.31× 耗时 |
| cold/1 | isolated | 861.462 | 808.441 | -6.2% | 46.613 | 17.34× 耗时 |

本批 60 组／8,626,122 次计时调用；各 Rust 进程先验证269 cases／46 expected throws。每组目标2秒，三轮轮换/反转顺序，未与本任务构建或测试并跑。1分钟负载范围 198.66–297.43。没有做显著性检验或生产 SLO 结论。

### 本批全部原始轮次

| 场景 | 实现 | r1 | r2 | r3 |
|---|---|---:|---:|---:|
| suite/1 | before-inline | 80.095 | 71.307 | 36.530 |
| suite/1 | after-inline | 32.812 | 63.098 | 30.041 |
| suite/1 | before-isolated | 640.454 | 141.686 | 375.832 |
| suite/1 | after-isolated | 514.203 | 82.086 | 516.681 |
| suite/1 | moejs | 24.648 | 22.588 | 26.813 |
| parallel/8 | before-inline | 68,114.737 | 67,757.934 | 75,500.848 |
| parallel/8 | after-inline | 62,607.731 | 76,130.342 | 71,901.552 |
| parallel/8 | before-isolated | 7,072.729 | 44,866.847 | 9,494.766 |
| parallel/8 | after-isolated | 15,206.982 | 6,525.939 | 10,030.550 |
| parallel/8 | moejs | 256,636.000 | 132,374.000 | 155,160.000 |
| parallel/32 | before-inline | 114,040.828 | 107,309.384 | 69,175.376 |
| parallel/32 | after-inline | 157,948.040 | 75,439.681 | 100,419.775 |
| parallel/32 | before-isolated | 14,501.984 | 81,687.054 | 69,461.998 |
| parallel/32 | after-isolated | 12,758.770 | 49,107.525 | 61,355.617 |
| parallel/32 | moejs | 389,282.000 | 340,945.000 | 331,248.000 |
| cold/1 | before-inline | 703.218 | 748.235 | 962.248 |
| cold/1 | after-inline | 777.102 | 946.547 | 1,277.647 |
| cold/1 | before-isolated | 993.134 | 849.715 | 861.462 |
| cold/1 | after-isolated | 772.628 | 824.189 | 808.441 |
| cold/1 | moejs | 46.613 | 46.050 | 50.034 |

## 4. 大 JSON 公开 Filter 合成组

512 messages，三轮每case1秒，含公开输入clone/整理/调度/JS/最终输出拥有化。**不是原始 moejs 语料，没有 Go comparator。** 对应 public-filter-final；不能把以下变化当作解释器加速倍数。

| 操作 | 模式 | before µs | after µs | 变化 |
|---|---|---:|---:|---:|
| unread | inline | 271.120 | 266.607 | -1.7% |
| unread | isolated | 279.166 | 283.910 | +1.7% |
| read_model | inline | 263.457 | 261.393 | -0.8% |
| read_model | isolated | 307.603 | 334.912 | +8.9% |
| read_one | inline | 290.410 | 292.249 | +0.6% |
| read_one | isolated | 361.534 | 392.360 | +8.5% |
| echo | inline | 563.261 | 547.957 | -2.7% |
| echo | isolated | 860.218 | 635.630 | -26.1% |
| edit_model | inline | 692.284 | 508.742 | -26.5% |
| edit_model | isolated | 1056.272 | 608.932 | -42.4% |
| wrap_subtree | inline | 578.573 | 506.789 | -12.4% |
| wrap_subtree | isolated | 796.327 | 613.198 | -23.0% |

严重争用批中 after-isolated/echo 有 **5409.120 µs** 慢轮，wrap_subtree 有 **4297.740 µs** 慢轮，均保留。不能只引用本阶段先前一轮约4%的合成收益；最终未证明全面、稳定的速度改善。

## 5. 测试、ABI 与尚未覆盖的边界

- 自适应最终工作区 all-features lib/tests：**829 passed、0 failed、6 ignored**；其中JS **89 passed、0 failed、1 ignored**；默认map JS **86 passed、0 failed、1 ignored**。
- 自适应严格Clippy与格式检查通过。相同C/FFI源码已通过ASan/UBSan、实际 bindgen+update-bindings 生成、编译器布局检查；freeze-audit记录了与该验证阶段逐字节相同，不冒称重新运行了不同的C实现。
- 无JS构建、WASM/shared边界、独立下游消费端通过；本阶段运行了 **13 项** JS/moejs benchmark Python单测。上一字节码阶段45项的口径不移用到本阶段。
- 初期测试修正：Rust回调返回对象的生命周期写法、eager差分中返回继承对象后的私有方法调用。最初失败日志保留。布局报告脚本最初因空白数量断言失败，已改为通用空白匹配；不涉及引擎代码修复。
- 未跑完整test262、跨平台真机、LSan；sanitizer不是内存安全证明。没有HTTP/网关容量结论。

## 6. 固定来源、构件与复跑

- moejs固定commit **648ef97a3a4cdfbfcc070d4f351e9be6a7a1eb11**；557个Git blobs重新验证。不是“最新moejs”。269 cases、46 expected throws、10 plugins、shim与原始语料未改，没有复制moejs实现代码。
- before为上一字节码阶段的最终构件独立副本；before/after不共用target。最终候选仅启用javascript，无profile探针；release thin-LTO/目标架构/原始适配器沿用。
- 本机macOS/aarch64 M1 Pro、8逻辑CPU。对比仍是宿主集成路径，不是纯解释器：restai公开Filter、clone/context/预算和隔离调度保留；moejs原适配器可共享冻结intrinsics、native Go helpers且MemoryLimit等默认项不同。isolated默认4条JS worker未改。
- cold为编译缓存预热后**新VM+call+close**，不是VM池、冷进程或每次重新编译源码。
- 阶段目录：`docs/benchmarks/quickjs-container-2026-10-22/`。baseline-source.tar.gz/json、baseline-binaries.json、final-source.tar.gz/json、changes.patch、freeze-audit.json为源码/构件证据；object-layout-proof.json、regenerated-bindings.rs.gz、upstream-audit.json、quiet-gate.json、resource-audit.txt为验证/环境证据。
- initial-stage与initial-probe为筛查；uniform-container-stage为被自适应策略替代的完整实现/六轮，不能混作最终构件成绩。所有日志含失败均打包进validation-evidence.tar.gz；没有归档第三方AGPL插件。

```sh
cargo build --locked --release --target aarch64-apple-darwin \
  --target-dir target/quickjs-container-rebuild --no-default-features \
  --features javascript --example moejs_bench --example javascript_shared_bench
sh scripts/check_quickjs_native.sh
python3 scripts/benchmark_javascript_compare.py --before BEFORE_BINARY \
  --after FINAL_BINARY --seconds 2 --rounds 3 --output NEW_ORIGINAL_DIR
python3 scripts/benchmark_javascript_shared.py --before BEFORE_SHARED_BINARY \
  --after FINAL_SHARED_BINARY --seconds 1 --rounds 3 --output NEW_SYNTHETIC_DIR
```

## 7. 剩余真正需要攻克的点（尚未实现，不当作收益）

1. 输出方向：只有证明无JS持有原输入时才能独占移交原始DOM；仍被JS保留时回退。必须保留1.0/-0、整数键顺序、toJSON、深度与result/state预算的既有规范化，不能直接返回原Value冒充等价。当前Host visitor仍重新构建拥有化输出，完整闭环尚未完成。
2. 按层批量物化与可追踪分配：目前首次展开仍使用每属性AUTOINIT及Rust回调，不是moejs那种直接子值/placeholder及块分配。进一步减少回调与跨层path元数据，需要新的GC/alias/重入验证。
3. 热解释器/Buffer/crypto通用执行路径与冷realm/bootstrap须分别分析；不能通过改shim为原生捷径、删除安全预算、共享可变intrinsics或VM池来伪造对标。

**持续目标仍在进行；本轮实现了原生容器机制及其成本修正，但没有完成性能验收，更没有证明追平moejs。**
