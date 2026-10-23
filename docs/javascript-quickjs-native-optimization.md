# QuickJS 原生惰性属性优化：实现、对照和限制

> 后续持续优化进展与最终新一轮成绩见 [持续优化阶段报告](javascript-moejs-performance-progress.md)。本页保留本阶段之前的历史结果，不代表当前最新构件。

日期：2026-10-22。此报告对应最终 payload-identity 修复后的代码，主结果只取 `paired-final` / `public-filter-final` / `unread-final`。之前的完整轮次仍保留，不能混成一个更好看的成绩。

## 1. 结论

本轮真正修改了 QuickJS-NG 0.15.1 / rquickjs-core、sys 0.12.2，并让项目实际使用这些补丁，不只是增加 JS Proxy 技巧。但**没有证据证明已经显著追近或超过 moejs，也没有证明所有大对象场景更快**。

最终原始套件 inline 热调用为 **28.107 → 27.268 µs**（中位数约 -3.0%），同批 moejs **7.236 µs**，仍约 **3.77 倍耗时**、**26.5% 吞吐**。默认 isolated 热调用 **110.585 → 109.142 µs**（约 -1.3%），不能当作显著优化。inline 冷实例中位数 **962.523 → 859.648 µs**（-10.7%），但某轮退化，仍不足以声称稳定改善。大 JSON 有升有降，部分返回整树场景明显退化，见下表。

机器不是独占环境；负载波动和调度干扰很大。这里不以新中位数宣称统计显著收益，不把 32 worker 的个别大幅提升归因于补丁，也不与昨天其他负载下的绝对数字直接比较。

## 2. 实际落地的内容

### 2.1 引擎内普通数据属性，替代输入 Proxy

新增 `JS_DefineHostLazyProperty` / `JS_DefineHostLazyArray`，复用 QuickJS AUTOINIT，属性属于真实普通 Object/Array，不是 JS accessor 或伪装的自定义类。键、原型、`Array.isArray`、描述符、冻结、删除、数组长度和别名语义均通过差分/回归检查。首次读计算并替换成普通数据属性；后续访问不再经过输入 Proxy/loader。覆盖和删除未读自有属性可丢弃旧值，不展开整个容器。

JSON request/response 继续共享此前的 `Arc<Value>` 原始 DOM；typed SSE/protocol/WS/context 继续有界 Rust arena，但也接入原生惰性属性。**这没有移除 generic 路径的完整 Rust 快照**。小输入仍走原 eager 阈值（256 项/约 8 KiB 有界 probe），没有为 benchmark 私改阈值。

### 2.2 一数组一块 metadata slab

批量 C API 一次分配数组的惰性 metadata，减少 Rust→C 调用和逐槽 malloc；每个槽仍独立持有可追踪的 loader/error 引用，最后一个惰性槽释放时回收 slab。失败允许目标部分初始化，调用方丢弃目标即可清理。该设计仍预先创建每个索引 slot，**不是 moejs 那种按容器 O(1) placeholder**；slab 降低常数，不改变 O(n) 建槽和 metadata 占用。

### 2.3 GC、重入和输出复用

loader、realm、sticky exception 由引擎追踪/释放。调用中额外持有 payload 和 owner/atom/realm；不让 JSProperty/shape 指针跨越 JS_Call。重入读/描述符见 undefined；任何写入/删除/重定义（包括显式写 undefined）改变 slot 身份，优先于缓存 loader 返回值。原型被回调移除时，外层读写重试仍持 owner root。

`JS_IsHostLazyPristine` 以引擎内槽类型、键数、prototype、数组 length/descriptor 校验完全未读子树，无需 JS 写 trap。输出仍保留精确身份表、Weak 生命周期、`toJSON`/用户 Proxy 副作用、深度/数字/字节/state 合并预算。**读过但未修改的子树尚不能像 moejs 一样恢复复用**；最终拥有所有权的 Rust 输出仍需分配，不是零拷贝。

### 2.4 初始化与输出键路径

把 state/standard/host/lazy/fetch/call 六段内部 bootstrap 合并为一个可信缓存字节码模块，setup 函数由初始化作用域持有；每个 VM 的 global/closure/state 和用户模块顶层仍重新实例化，不共享可变 intrinsics，不用 VM 池冒充冷启动。标准库仍按需求加载，hook 仍动态查找，支持脚本替换 hooks 成员。

JS→Rust 解码保留枚举得到的 Atom，避免每个字段先转 Rust string 再重新 intern。顺便修复上游 Atom::to_string 用 CStr 截断 NUL 键的问题，改为明确长度并校验 UTF-8。

### 2.5 依赖和维护边界

`vendor/rquickjs-core` / `vendor/rquickjs-sys` 来源、crate SHA256、许可证及改动清单见 `vendor/README.md` 和 `vendor/rquickjs-provenance.json`。runtime 直接将本地 core 别名为 rquickjs，core 用相邻 sys 路径；独立下游消费端验证成功，**不依赖下游会忽略的根 workspace [patch]**。

runtime 仍 `#![forbid(unsafe_code)]`，但 vendored 绑定新增 unsafe FFI、引擎有本地 C 改动，不能再说本轮完全没有新增 unsafe。已有预编译 bindings 和 bindgen 分支都声明这些 API；本轮只实际构建了 macOS 已提供的 bindings，未运行 bindgen 生成或跨平台真机验证。升级依赖时必须重新审查这些补丁。

## 3. 测量口径

- 固定 moejs commit `648ef97a3a4cdfbfcc070d4f351e9be6a7a1eb11`，本轮重新校验 **557 个 Git blob**；不是声称测试了最新 HEAD。
- 原始 269-case / 46 预期抛错、10 插件语料、JS host shim、公开 Filter harness 均未修改。每个 Rust 计时进程先做全部 expected 输出/错误验证，Go 保留上游 warmup/check。结果是两套宿主集成路径，不是纯解释器隔离比较。
- before 从本轮初始完整源码快照重建；after 来自最终代码；分别使用**完全独立 target 目录**，同一 release profile/target/feature。
- 三轮，每组目标 2 秒，旋转/反转五种引擎模式顺序；Go PGO off。所有本任务编译/测试在最终计时前结束；不终止任何用户后台进程。
- 默认隔离 executor、超时、interrupt、内存/host 保留预算、输入/输出/state 数字和深度校验均未删减。moejs 原适配器的默认共享冻结 intrinsics、原生宿主 API、未设置 MemoryLimit 等差异也未被伪装成完全一致。
- 并发 ns/op 是吞吐倒数，不是延迟；p50/p99 详见原始结果。cold 是编译缓存已预热后的“新实例+call+close”，不是冷进程或每次重新编译源码。

最终原始组共 **60 组 / 8,200,767 次调用**。原始测量 load average(1m) **6.14–30.70**；宿主为 Apple M1 Pro/8 逻辑 CPU（沿用已记录硬件信息），无法给出独占 CPU 的性能保证。

## 4. 原始 moejs 套件：全部主结果

串行/cold 的单位为 µs，越低越好；并发是 calls/s，越高越好。“变化”按对应原始指标计算，正号不一定代表变好。

| 场景 | 模式 | before | after | 变化 | 同批 moejs |
| --- | --- | ---: | ---: | ---: | ---: |
| 串行热调用 | inline | 28.107 | 27.268 | -3.0% | 7.236 |
| 串行热调用 | isolated | 110.585 | 109.142 | -1.3% | 7.236 |
| 8 worker 吞吐 | inline | 81,847.158 | 86,314.345 | +5.5% | 319,281.000 |
| 8 worker 吞吐 | isolated | 42,227.932 | 42,686.899 | +1.1% | 319,281.000 |
| 32 worker 吞吐 | inline | 59,793.938 | 79,277.303 | +32.6% | 183,039.000 |
| 32 worker 吞吐 | isolated | 43,016.018 | 41,981.951 | -2.4% | 183,039.000 |
| 每次新建 VM + call | inline | 962.523 | 859.648 | -10.7% | 55.232 |
| 每次新建 VM + call | isolated | 1,220.072 | 1,196.377 | -1.9% | 55.232 |

原始输入主要是小 packet，未触发大对象原生惰性转换；这张表主要观察固定调用/解码/冷初始化路径和环境，不能把小幅差异解释为 native lazy 已经全面获胜。32 worker 的跨轮/跨引擎波动尤其大。

## 5. 大型 JSON：公开 Filter API，单列合成结果

512 条 messages；同一 example 链接前后版本。计时包括 input.clone、所有权准备/map 整理、调度、输入/输出桥接和最终 Rust JSON 分配；context_fields=[] 对齐。每 case 先 20 次完整 expected 预热，三轮各 1 秒。**不是原始 moejs 输入，没有 Go comparator**。

| 操作 | 模式 | before µs | after µs | 耗时变化 |
| --- | --- | ---: | ---: | ---: |
| 不读输入 | inline | 316.579 | 306.102 | -3.3% |
| 不读输入 | isolated | 396.806 | 418.543 | +5.5% |
| 只读 model | inline | 383.308 | 285.480 | -25.5% |
| 只读 model | isolated | 384.195 | 435.175 | +13.3% |
| 只读首条消息 | inline | 382.058 | 290.317 | -24.0% |
| 只读首条消息 | isolated | 484.968 | 425.714 | -12.2% |
| 返回整棵输入 | inline | 557.821 | 916.784 | +64.4% |
| 返回整棵输入 | isolated | 857.004 | 763.864 | -10.9% |
| 修改 model 后返回 | inline | 616.233 | 868.072 | +40.9% |
| 修改 model 后返回 | isolated | 722.919 | 925.177 | +28.0% |
| 新对象包裹 messages | inline | 625.453 | 982.933 | +57.2% |
| 新对象包裹 messages | isolated | 890.876 | 718.250 | -19.4% |

不能忽略返回整树/修改后返回/包装子树的退化，也不能把其他行的大幅下降直接认定为可靠收益。完整各轮/min/max、负载均保留。原生 per-slot metadata、dictionary 数组、逐槽导出验证仍有成本，而现有公开 API 的 DOM 整理/验证和输出拥有化成本没有消失；这些是机制上的剩余开销，**不是本轮已做 profile 证明的逐项归因**。

## 6. 原语料追加未读大分支：另一个合成场景

保留原 plugin/hook/path/args/expected，packet 仅追加 512 行 `__lazy_unread`，与上游原始成绩严格分开；每组三轮各 2 秒，269-case 验证仍通过。

| 模式 | before µs | after µs | 耗时变化 |
| --- | ---: | ---: | ---: |
| inline | 501.304 | 363.200 | -27.5% |
| isolated | 479.434 | 468.551 | -2.3% |

## 7. 验证和已修复的问题

- 最终 workspace all-features lib/tests：**816 passed、0 failed、6 ignored**。
- JS all-features：**76 passed、0 failed、1 ignored**；默认 map JS：**73 passed、0 failed、1 ignored**。
- ASan + UBSan C 压力测试通过：多次重入/GC、原型脱离、循环 loader、sticky error、array 缩短与 0–32 KiB 分配余量扫描/部分初始化清理。不是完整 test262、LSan 或形式化内存安全证明。
- runtime all-features lib/tests Clippy `-D warnings`、修改文件 rustfmt check、无 JS 构建、WASM 依赖边界、45 项 benchmark Python 单测均通过；独立 workspace 路径嵌入消费端通过。
- 差分回归覆盖反射、冻结/密封、稀疏数组、重复键、NUL 键、输出 toJSON/用户 Proxy、预算、保留与取消。新增显式 undefined 重入写入，防止“占位 undefined”错误覆盖 callback 修改。
- 初期 SIGABRT 来自已有 dense array 元素错误路径和 C 源未被 build.rs 正确跟踪；补上转换后存在性检查和 rerun-if-changed 后重建通过。随机差分还发现慢数组缩短时 shape 压缩漏删元素，改为逆向遍历并验证，不隐藏这些失败记录。

## 8. 尚未解决，以及下一步优先级

1. 按**容器**原生 placeholder，避免首次包装就为宽数组/对象预建所有 slot；这比继续微调 JS Proxy 更接近 moejs 的关键结构。需覆盖所有引擎快路径和 GC，不能把当前 AUTOINIT slab 当成已完成。
2. 安全恢复“读过但未修改”子树复用，而不绕过 getters/toJSON/用户 Proxy；先建立精确对象/子树关系和正确性证明，再谈 fast path。
3. 用采样/分段 profile 分离宿主 API、字节码执行、序列化和隔离调度。当前原始套件四倍左右的差距，不能全归因于 QuickJS、Rust↔C 或语言差异。
4. 当前每会话仍完整建立独立 runtime/context 和可变内建对象。若引入共享冻结 intrinsics，应作为明确兼容模式设计，不得偷偷改变默认可变 JS 语义、隔离和内存预算。

本轮适合评价为**已落地并验证的引擎级结构实验，性能仍不满足追平目标**；不建议据此立即重写完整 Rust JS 引擎，或声称网关吞吐提升了数倍。

## 9. 证据和复跑

归档目录：`docs/benchmarks/quickjs-native-2026-10-22/`。

- `audit.json`：最终源码/二进制指纹、预算与测试口径、分场景组数/调用数/负载。
- `freeze-source.json`、`baseline-source.tar.gz`、`after-source.tar.gz`、`changes.patch`、`vendor-changes.patch`：前后源码和依赖补丁。
- `paired-final/`、`public-filter-final/`、`unread-final/`：最终交付代码的全部原始组/CSV/JSON/provenance。
- `paired/`（初批）、`paired-confirm/`（依赖接线后、identity 修复前）及对应 synthetic 组、`pre-path-*` / `pre-identity-*` 快照：保留过程版本，不与最终主表混算、不按快慢筛轮。
- `.log` 被仓库通用 ignore 规则忽略，另打包进 `validation-evidence.tar.gz`；第三方 AGPL 测试插件只留 ignored target，不分发入源码归档。

```sh
# before 解压 baseline-source.tar.gz 到独立目录并独立 target 构建同一 examples。
cargo build --locked --release --target aarch64-apple-darwin \
  --target-dir target/quickjs-native-after --no-default-features --features javascript \
  --example moejs_bench --example javascript_shared_bench
sh scripts/check_quickjs_native.sh
python3 scripts/benchmark_javascript_compare.py --before BEFORE_MOEJS_BENCH \
  --after AFTER_MOEJS_BENCH --seconds 2 --rounds 3 --output NEW_ORIGINAL_OUTPUT
python3 scripts/benchmark_javascript_shared.py --before BEFORE_SHARED_BENCH \
  --after AFTER_SHARED_BENCH --seconds 1 --rounds 3 --output NEW_SYNTHETIC_OUTPUT
python3 scripts/benchmark_javascript_lazy.py --before BEFORE_MOEJS_BENCH \
  --after AFTER_MOEJS_BENCH --seconds 2 --rounds 3 --output NEW_UNREAD_OUTPUT
```

固定上游和 Go comparator 的准备方法沿用 `docs/moejs-benchmark.md`；不要用父目录 git rev-parse 的 restai HEAD 误报为 moejs commit，应验证上游树/文件。

### 原始套件各轮指标（不删慢轮）

串行/cold 为 µs；并发为 calls/s，依次 r1/r2/r3。

| 场景 | 引擎 | 全部三轮 |
| --- | --- | ---: |
| 串行热调用 | before-inline | 27.852, 28.107, 28.675 |
| 串行热调用 | after-inline | 27.268, 27.221, 28.040 |
| 串行热调用 | before-isolated | 110.585, 113.370, 110.316 |
| 串行热调用 | after-isolated | 109.212, 108.577, 109.142 |
| 串行热调用 | moejs | 7.262, 7.000, 7.236 |
| 8 worker 吞吐 | before-inline | 81,847.158, 89,171.061, 37,417.663 |
| 8 worker 吞吐 | after-inline | 86,314.345, 87,970.813, 39,554.098 |
| 8 worker 吞吐 | before-isolated | 42,918.742, 42,227.932, 40,807.207 |
| 8 worker 吞吐 | after-isolated | 44,281.140, 42,686.899, 38,269.224 |
| 8 worker 吞吐 | moejs | 330,483.000, 319,281.000, 160,666.000 |
| 32 worker 吞吐 | before-inline | 78,215.935, 59,793.938, 59,688.312 |
| 32 worker 吞吐 | after-inline | 79,277.303, 67,659.779, 85,668.916 |
| 32 worker 吞吐 | before-isolated | 31,620.672, 44,706.459, 43,016.018 |
| 32 worker 吞吐 | after-isolated | 41,981.951, 39,767.875, 54,031.790 |
| 32 worker 吞吐 | moejs | 143,350.000, 183,039.000, 313,491.000 |
| 每次新建 VM + call | before-inline | 881.130, 962.523, 1,055.861 |
| 每次新建 VM + call | after-inline | 829.615, 859.648, 1,492.179 |
| 每次新建 VM + call | before-isolated | 887.653, 1,220.072, 2,521.344 |
| 每次新建 VM + call | after-isolated | 1,083.233, 1,196.377, 1,416.349 |
| 每次新建 VM + call | moejs | 54.498, 55.232, 70.186 |
