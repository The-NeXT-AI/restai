# QuickJS 对标 moejs：持续优化阶段进展

> 后续正则优化、完整对标与最新采样见 [QuickJS RegExp优化进展](javascript-quickjs-regexp-optimization.md)；本页历史成绩不改。

> 后续字节码阶段结果见 [QuickJS 可信字节码优化与对标结果](javascript-bytecode-optimization.md)。以下为历史阶段成绩，未重写。

日期：2026-10-22（Asia/Shanghai）。**目标仍在进行，尚未追平 moejs。** 本报告的主成绩来自最终读取复用版 `paired-final` / `public-filter-final`，不把前一个阶段或历史负载下的快轮混入。

## 1. 本阶段实际落地

1. 直接将 Serde map 键转成 Atom，删除中间 `serde_json::Value` 和借用字符串的复制；Encoder 借用 Ctx，减少逐值上下文引用增减。预算仍计入全部键和值，包括重复键。
2. 安全 own-data 专用接口和原生批量构造：`JS_NewHostObjectFrom`、`Object::from_data`、`Array::from_values`。对象 shape 按完整 key/flags/prototype 匹配；每个 context 最多缓存 32 个、每个至多 64 键的 immutable shape。GC 追踪并计入 VM 堆，不缓存可变输入值。重复键保持首次位置/最后值；NUL、数字键、`__proto__` 和 OOM 路径有回归。没有直接暴露存在共享 shape 断言/所有权风险的上游 `JS_NewObjectFrom`。
3. 标准库同步原生调用借用并校验引擎文本，减少 Rust String 临时分配；编码表不再逐次创建；decode/hash-new/hash-finish 使用窄原生入口。Buffer 方法、key/algorithm 转换、孤立代理项、NUL、哈希上下文数量和字节预算保留。
4. isolated worker 对任务先 poll 一次，同步就绪则直接完成，Pending 才交给 JoinSet。没有把脚本移到网络 reactor，也没有增加默认 4 条 JS worker 或删掉 cleanup/admission/cancel 限制。已测首 poll panic、Pending 重唤醒及既有取消/析构回归。
5. 新增 `JS_IsHostLazyUnchanged`：call-scoped 表记录已物化值及原位置；引擎无副作用检查 own data/identity/order，Rust 递归证明已跟踪子对象，并保留 inherited toJSON 检查。允许“读取后未修改”及已观测值改回原值的分支复用；未跟踪的小对象、getter、删除重排、子树改动等无法证明的情况保守回退。每条 observation 保守保留 1 KiB host lease，调用结束释放，脚本保留输入不会延长身份记录。每容器最多记录 64 个属性；超过 256 键的 map 不扫描原位置，超限保守回退，避免超宽对象的近似平方开销。
6. `javascript-profile` 是可选诊断 feature；正式成绩仅启用 javascript，无探针。

runtime 的 `#![forbid(unsafe_code)]` 保持；C/unsafe FFI 改动在 vendor，不能称为“没有新增 unsafe”。没有复制 moejs 代码、修改原始插件/269 用例/shim，或关闭超时、interrupt、内存和结果/state 预算。

## 2. 同批原始套件：最终三轮中位数

串行、冷实例单位 µs，越低越好；并行单位 calls/s，越高越好，不能将吞吐倒数解释成单请求延迟。

| 场景 | 模式 | 本轮前 | 最终版 | 变化 | 同批 moejs | 最终耗时倍数／吞吐比例 |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 热调用 | inline | 25.044 | 19.799 | -20.9% | 6.540 | 3.03× |
| 热调用 | isolated | 38.492 | 28.719 | -25.4% | 6.540 | 4.39× |
| 8 worker | inline | 150,225.762 | 192,933.181 | +28.4% | 540,884.000 | 35.7% |
| 8 worker | isolated | 66,464.040 | 82,825.556 | +24.6% | 540,884.000 | 15.3% |
| 32 worker | inline | 150,125.594 | 198,112.753 | +32.0% | 566,500.000 | 35.0% |
| 32 worker | isolated | 79,054.525 | 103,042.033 | +30.3% | 566,500.000 | 18.2% |
| 新 VM+call+close | inline | 758.283 | 759.339 | +0.1% | 41.614 | 18.25× |
| 新 VM+call+close | isolated | 805.331 | 796.020 | -1.2% | 41.614 | 19.13× |

共 60 组／16,202,182 次计时调用；每个 Rust 进程先完整验证 269 cases／46 expected throws。Go comparator 保持固定上游检查。三轮旋转/反转执行顺序、每组目标 2 秒，期间本任务无构建或测试并跑。

**冷实例没有可靠改善。** before/after 几乎不变，全部轮次保留；不能仅凭中位数小幅变化宣称解决冷启动。桌面非独占，1 分钟 load average 为 7.32–51.77，未做统计显著性或生产 SLO 结论。

固定 moejs commit `648ef97a3a4cdfbfcc070d4f351e9be6a7a1eb11` 的 557 个 Git blob 本阶段重新验证通过；不是“最新 moejs”。before 为上阶段最终二进制副本，SHA256 与上阶段 `paired-final` 的 after 完全一致，源码保存在本轮 baseline；本轮 after 在独立 `after-build` target 构建，没有与 baseline 共享产物。沿用 M1 Pro／8 逻辑 CPU 的桌面环境。

口径仍是两套宿主集成路径，不是纯解释器：restai 经过公开 Filter、输入 DOM clone、context、预算和调度；moejs 可共享冻结 intrinsics、使用 native Go helpers，原适配器未设置同等 MemoryLimit。不能将所有差距归因于 Rust/C 或 QuickJS。cold 为编译缓存预热后新 VM+call+close，无 VM 池，不是冷进程或重新编译源码。

### 所有原始轮次（不筛选）

| 场景 | 实现 | r1 | r2 | r3 |
| --- | --- | ---: | ---: | ---: |
| suite/1 | before-inline | 25.039 | 25.820 | 25.044 |
| suite/1 | after-inline | 19.991 | 19.799 | 19.566 |
| suite/1 | before-isolated | 38.492 | 37.905 | 38.522 |
| suite/1 | after-isolated | 28.719 | 28.676 | 29.059 |
| suite/1 | moejs | 6.540 | 6.501 | 6.586 |
| parallel/8 | before-inline | 150,225.762 | 159,780.877 | 148,154.438 |
| parallel/8 | after-inline | 192,933.181 | 197,538.108 | 192,887.811 |
| parallel/8 | before-isolated | 66,464.040 | 67,213.365 | 65,602.378 |
| parallel/8 | after-isolated | 80,307.368 | 82,825.556 | 83,539.497 |
| parallel/8 | moejs | 560,068.000 | 540,884.000 | 480,796.000 |
| parallel/32 | before-inline | 143,829.583 | 150,125.594 | 155,839.777 |
| parallel/32 | after-inline | 185,625.357 | 204,601.904 | 198,112.753 |
| parallel/32 | before-isolated | 79,600.456 | 79,054.525 | 78,900.901 |
| parallel/32 | after-isolated | 103,042.033 | 103,364.099 | 98,760.830 |
| parallel/32 | moejs | 558,791.000 | 566,500.000 | 567,111.000 |
| cold/1 | before-inline | 758.283 | 765.271 | 753.946 |
| cold/1 | after-inline | 759.339 | 758.046 | 768.128 |
| cold/1 | before-isolated | 805.331 | 799.033 | 807.701 |
| cold/1 | after-isolated | 794.534 | 796.909 | 796.020 |
| cold/1 | moejs | 41.989 | 41.614 | 40.208 |

## 3. 大型 JSON 公开 Filter 合成测试

512 messages；每个操作预热后完整 expected 比较，三轮每 case 1 秒；含输入 clone、map 整理、调度和最终拥有化输出。context_fields=[]。**不是原始 moejs 输入，没有 Go comparator。**

| 操作 | 模式 | before µs | after µs | 耗时变化 |
| --- | --- | ---: | ---: | ---: |
| unread | inline | 236.561 | 236.485 | -0.0% |
| unread | isolated | 251.974 | 246.079 | -2.3% |
| read_model | inline | 236.758 | 236.749 | -0.0% |
| read_model | isolated | 251.668 | 246.206 | -2.2% |
| read_one | inline | 260.149 | 254.508 | -2.2% |
| read_one | isolated | 271.400 | 264.323 | -2.6% |
| echo | inline | 472.399 | 469.805 | -0.5% |
| echo | isolated | 487.399 | 479.810 | -1.6% |
| edit_model | inline | 495.638 | 488.676 | -1.4% |
| edit_model | isolated | 515.925 | 498.338 | -3.4% |
| wrap_subtree | inline | 492.667 | 489.849 | -0.6% |
| wrap_subtree | isolated | 514.245 | 501.840 | -2.4% |

这些场景没有证明大对象出现大幅提速，不应把几个百分点当成稳定收益。六个旧 synthetic case 没有专门隔离“读后返回整树”的新 fast path，因此本轮对此只证明了正确性与实际命中（回归中的整根 recovered=1），不能声称测得其独立加速倍数。阶段一 `public-filter` 中 isolated/read_one 有明显慢轮，保留但不混入最终结果。

## 4. 分段诊断：用来决定下一步，不充当正式成绩

以下为带探针的单次诊断均值；不同进程、没有统计置信区间。execute 包含脚本和其同步宿主 API，不等同于解释器 opcode 自耗时。最后一列记录于 observation 上限防护前，不是最终正式构件计时；主成绩只取加防护后重新构建并实测的 paired-final。

| 阶段 | 初始 µs | 直接键/数据属性 µs | 批量构造 µs | 读取复用诊断 µs |
| --- | ---: | ---: | ---: | ---: |
| call.input | 7.061 | 5.778 | 3.850 | 3.926 |
| call.context | 2.841 | 2.413 | 1.043 | 1.042 |
| call.execute | 10.693 | 10.087 | 9.708 | 9.333 |
| call.output | 2.661 | 2.480 | 2.486 | 2.494 |

输入/context 已减少，但 execute 仍是大头，而且其诊断均值本身就高于 moejs 的完整热调用。当前容器懒包装仍 O(n) 预建所有属性/数组 metadata；不是 moejs 的 O(1) 容器 placeholder。generic typed/context 大对象仍需要完整 Rust arena；恢复复用也没有覆盖未跟踪的 eager 小容器。

冷诊断中，context 创建、字节码装载与模块顶层执行仍昂贵。早期 cold profile 每次 Drop 打印累计数据，严重干扰总时长，不能用它当冷实例正式成绩。初始化 hot profile 还包含首次编译，不能将 declare 数字全部当成 warm 装载。

下一阶段按证据继续：
1. 采样分离 execute 中的 opcode、JSON、正则和宿主库热点，评估有界、GC 安全且以 immutable shape 为 guard 的原生属性读取缓存，减少真实热执行成本（尚未实现）；不改 benchmark shim 为原生作弊捷径。
2. 设计真正按容器的 native placeholder，覆盖 get/set/define/delete/keys/descriptors/Array/GC 快路径后，才扩大小 packet 覆盖；不能靠换成 Proxy 或私改阈值宣布达标。
3. 减少冷初始化和可信字节码装载成本；任何共享 mutable intrinsics 或池化模式都不能偷换默认隔离/new-VM 口径。
4. 为已读取的小容器建立有界证明，再扩大输出复用；不能跳过 getters/toJSON。

## 5. 验证及仍未覆盖的内容

- 最终 workspace all-features lib/tests：**824 passed、0 failed、6 ignored**。
- JS all-features：**84 passed、0 failed、1 ignored**；默认 map：**81 passed、0 failed、1 ignored**。
- 最终严格 Clippy、无 JS 构建、WASM 依赖边界、独立 workspace 下游消费端通过；45 项 Python benchmark 单测通过。修改文件 rustfmt 检查通过（模块排序首次失败后已修正）。
- ASan/UBSan 通过：既有 lazy reentry/GC/数组 shrink/OOM，新增 bulk shared-shape、duplicate/OOM 借用所有权和读取后导出顺序检查。
- 初期 bulk C 哈希索引符号错误导致 SIGSEGV，已修复并重新通过 sanitizer；初期 profile 插入错位导致 no-JS 构建失败，已修复；中间测试对未被读取过的覆盖后恢复要求过强，已改为观测后恢复并保守回退。失败日志均保留。
- 未跑完整 test262、bindgen 生成、跨平台真机；sanitizer 不等同于内存安全证明。没有新增 HTTP/网关容量结论。

## 6. 证据与复跑

归档目录：`docs/benchmarks/quickjs-moe-goal-2026-10-22/`。主成绩仅用 `paired-final` / `public-filter-final`。`paired-valid` / `public-filter` 为读取复用前阶段；`read-reuse-v1` 保存未加 observation 防护版本的源码、报告和完整成绩，不混入最终成绩；`paired` 首次因 baseline 副本缺少执行位未产生计时，恢复权限后使用新目录，不覆盖失败记录。

- `baseline-source.tar.gz`／`before-source.json`／`before-binaries.json`：本阶段初始源码与构件。
- `final-source.tar.gz`／`final-source.json`／`goal-changes.patch`：最终源码与本阶段全部差异。
- `after-source.tar.gz`／`after-source.json`：阶段一源码，不混为最终版。
- `audit-final.json`／`measurement-audit-start.json`／`final-build-audit.json`：源码、版本、构件、验证和口径。
- 分段 `.jsonl`、各轮 `.txt`/JSON/CSV、`validation-evidence.tar.gz`：完整结果和诊断/失败/测试日志。没有归档第三方 AGPL 插件；插件仍在 ignored target。

```sh
# 前后源码解压到不同目录，使用各自独立 target 构建相同 examples。
cargo build --locked --release --target aarch64-apple-darwin \
  --target-dir target/quickjs-goal-final-rebuild --no-default-features \
  --features javascript --example moejs_bench --example javascript_shared_bench
sh scripts/check_quickjs_native.sh
python3 scripts/benchmark_javascript_compare.py --before BEFORE_BINARY \
  --after FINAL_BINARY --seconds 2 --rounds 3 --output NEW_ORIGINAL_DIR
python3 scripts/benchmark_javascript_shared.py --before BEFORE_SHARED_BINARY \
  --after FINAL_SHARED_BINARY --seconds 1 --rounds 3 --output NEW_SYNTHETIC_DIR
```

固定上游和 Go comparator 的准备沿用 `docs/moejs-benchmark.md`；仍需保留宿主和适配器差异。**本报告是阶段进展，不是“优化完成”或“达到对标”的验收。**
