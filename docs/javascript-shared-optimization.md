# 共享宿主 JSON 与未读输出子树复用

日期：2026-10-21。承接上一轮 [按访问惰性桥接](javascript-lazy-optimization.md)。

## 1. 结论

**本轮已落地所有权与输出方向的结构性优化，但没有追平 moejs。**

- 大对象公开 Filter API 完整回传耗时降低约 **59%–61%**，修改顶层字段后回传降低约 **59%–60%**，稀疏读取降低约 **20%–25%**。计入两边相同的输入 clone、完整数据准备、executor 调度和最终输出分配。
- 原始 moejs 269-case 小对象套件没有明显提升：inline 串行略慢，isolated 基本持平，8 worker 吞吐略降。大对象压测不能代替原始成绩。
- 原生 exotic 类安全接口已做独立编译实验；没有进入生产，也没有宣称去掉 Proxy。

## 2. 实现与安全边界

### 2.1 共享拥有所有权的输入

`shared.rs` 为 Filter 的 `on_request` / `on_response` 增加专用包装。小输入继续直接 Serde→JS；达到原有 bounded probe 阈值的大 JSON，在 JS worker 内首次准备并移入 `Arc<Value>`，所有惰性分支共享同一原始 DOM，不再复制完整字符串／键到 arena。

serde_json::Map 不暴露保留容量。为了同时覆盖 BTreeMap 与 preserve_order/IndexMap，将 map 的键和值**移动**到紧凑 map：会分配 map 结构，但不复制已有字符串 buffer。数组按实际 capacity、字符串按 capacity、map 按重整后的保守节点占用计量；回调／路径也有租约。宿主保留上限沿用 memory_limit，独立于 QuickJS 自身 heap 限制，不等于整个进程 RSS 上限。可选宿主预算不足时回退 eager，不取消输入字节、深度或安全数字校验。

准备工作在配置为 isolated 时留在 JS worker，不把完整 map 整理搬到网络 reactor。原有 bounded probe 仍在调用方；同步 Rust 准备/回调本身不具备硬实时可抢占性。

### 2.2 未读结果／子树复用

一次 hook 内有精确 `Value` 身份表，原生回调仅持其 `Weak` 引用，表本身只活在 QuickJS context 的调用范围。没有跨调用 registry，没有原始指针／概率身份 hash，也没有由 Rust 回调强持 JS handle 形成 GC 环。保留的旧输入仍有独立生命周期；旧 registry 失效后按普通解码处理。

**只复用完全未读的容器。** 首次读取一个实际自有属性、批量物化、写／删／defineProperty／preventExtensions／setPrototypeOf 都保守取消该容器整棵树的复用；批量物化后仍可撤掉 Proxy traps。即使读取出来的是小型 eager 子对象，也不会漏掉之后的别名修改。已变化祖先走常规解码，其尚未读取的大子树仍可直接导出。

返回值先遵守原有 normalize/toJSON 规则，再尝试身份匹配。外层用户 Proxy 是不同身份，不旁路其 traps。Object/Array 原型链存在 toJSON 属性（包括只返回 undefined 的 getter）或原型链变化时，不启用快速导出。宿主 visitor 直接供给最终 Serde 目标，不构造 JS 值或临时克隆 DOM；它仍逐层计量输出深度／字节、校验数字、执行 1.0→1 / -0→0 归一化和 JS 整数索引键顺序。输出与 state 合并预算不变。

### 2.3 明确未完成的部分

- **不是完整零拷贝**：最终 serde_json::Value 必须拥有输出字符串／map／数组；若 JS 仍保留原输入，undefined/null 保留 Rust 原值时也可能需要 clone。Arc 唯一时才可 move。
- 读过但最终未修改的子树目前不恢复复用；这比 moejs 的 unchanged 验证更保守，没有实现完整 descendant dirty graph／原位恢复。
- typed SSE / protocol / WebSocket / context 继续既有 generic arena/eager 路径；isolated metadata 快照复制尚未移除。
- 数组仍是原生 Array target + Proxy；初始占位键、按访问回调、完整预算扫描、最终分配仍有成本。

## 3. 原始 moejs 套件：同批前后／Go

固定 moejs commit `648ef97a3a4cdfbfcc070d4f351e9be6a7a1eb11`，恢复的上游源已逐个核对 **557 个 Git blob**；10 个任务插件按固定 new-api commit 的 blob hash 验证。原始 corpus 269 项／46 预期抛错，fixture 与未修改 harness 的 SHA256 对齐上一轮证据。

3 轮，每组目标 1 秒，轮间旋转／反转 before-isolated / after-isolated / before-inline / after-inline / moejs；**60 组，7,647,634 次调用**。每个 Rust 组均先执行 269 项完整 expected 值／错误验证；Go 保留原始 suiteWarmup / Check，计时循环沿用上游 shape/error 检查。表取各轮统计量中位数；并发 ns/op 是吞吐倒数，不是单调用延迟。PGO off，默认资源与 executor 配置未删减。

| 场景 | 模式 | 上一版 | 本版 | 变化 |
| --- | --- | ---: | ---: | ---: |
| 串行热调用 | inline | 25.390 µs | 25.892 µs | +2.0% |
| 串行热调用 | isolated | 38.758 µs | 38.825 µs | +0.2% |
| 8 worker 吞吐 | inline | 148,045/s | 144,073/s | -2.7% |
| 8 worker 吞吐 | isolated | 66,618/s | 63,449/s | -4.8% |
| 32 worker 吞吐 | inline | 142,132/s | 148,595/s | +4.5% |
| 32 worker 吞吐 | isolated | 77,999/s | 79,577/s | +2.0% |
| 每次新建 VM 并调用 | inline | 803.111 µs | 808.521 µs | +0.7% |
| 每次新建 VM 并调用 | isolated | 847.907 µs | 860.863 µs | +1.5% |

同批 moejs：串行 **6.385 µs**，8 worker **530,690/s**，冷实例 **41.705 µs**。原始输入都是小 packet，本轮的大对象共享／子树复用不会自动解决它的主要开销。inline 串行仍约为 moejs 的 4.1 倍耗时；不把 32 worker 的个别上升当作本轮结构优化的因果证明。

宿主为 8 逻辑 CPU 的 M1 Pro，非独占，原始套件测量期间 load average(1m) **4.84–20.81**；轮数较少，不能把 0%–5% 的变化解释成统计显著收益。没有删掉慢轮。

## 4. 独立大型 JSON：公开 Filter API

`javascript_shared_bench` 使用同一份新 harness 分别链接前后版本；512 条 messages，包含文本和 metadata。每进程先 20 次带完整断言预热，之后每个 case 目标 0.5 秒；3 轮，前后和模式反向交替。计时**包含** input.clone、Input 准备（map 整理）、公开 on_response_async、隔离调度、JS 和最终 JSON 分配。context_fields=[] 明确对齐两边。

**这是新合成 workload，不是原始 moejs 语料，也没有 Go 对照。** 72 组，89,331 次计量调用；原始轮次、构件与 harness SHA256 均保留。

| 操作 | 模式 | 上一版 µs | 本版 µs | 耗时变化 |
| --- | --- | ---: | ---: | ---: |
| 不读输入，返回小对象 | inline | 322.495 | 242.019 | -25.0% |
| 不读输入，返回小对象 | isolated | 329.403 | 254.664 | -22.7% |
| 只读 model | inline | 314.173 | 238.816 | -24.0% |
| 只读 model | isolated | 329.973 | 254.817 | -22.8% |
| 只读首条消息 | inline | 324.445 | 247.461 | -23.7% |
| 只读首条消息 | isolated | 339.855 | 270.510 | -20.4% |
| 返回整棵输入 | inline | 1211.656 | 471.610 | -61.1% |
| 返回整棵输入 | isolated | 1217.715 | 497.242 | -59.2% |
| 修改 model 后返回整棵树 | inline | 1206.287 | 484.131 | -59.9% |
| 修改 model 后返回整棵树 | isolated | 1212.167 | 499.148 | -58.8% |
| 在新对象中返回 messages | inline | 1220.159 | 482.427 | -60.5% |
| 在新对象中返回 messages | isolated | 1217.612 | 499.620 | -59.0% |

这是本轮主要收益：少做一次完整 Rust arena 快照，并在输出方向跳过未读数据的 JS 物化。不是 JS 解释执行本身快了数倍。

## 5. 旧语料追加未读大分支：单列结果

原有 benchmark_javascript_lazy.py 不修改插件／hook/path/args/expected，仅在 packet 增加 512 行 __lazy_unread 分支，仍调用未修改的 public Filter harness。它也不是原始 moejs 输入，没有 Go 对照。

3 轮、目标 1 秒，12 组／33,894 次调用，269-case／46 预期抛错验证全部通过。

| 模式 | 上一版 µs | 本版 µs | 耗时变化 |
| --- | ---: | ---: | ---: |
| inline | 399.790 | 319.687 | -20.0% |
| isolated | 415.950 | 342.116 | -17.8% |

## 6. 内部桥接微基准（不代替公开 API）

同一个 release test 构件同时测试 eager、旧 arena、shared。5 轮正反交替，每轮预热 20 次／计量 200 次。这里的 shared 输入已是拥有所有权的 Arc，**不包含**公开 API 前的输入 clone / map 整理／executor 调度；不能直接拿此处百分比声称网关提速。最终一轮组在本任务所有编译／测试结束后执行，探索性、存在重叠负载的旧日志另存为 exploratory，不计入下表。

| 操作 | eager µs | arena µs | shared µs |
| --- | ---: | ---: | ---: |
| unread | 475.002 | 217.926 | 51.952 |
| read_model | 474.327 | 218.582 | 53.009 |
| read_one | 473.882 | 228.564 | 62.171 |
| echo | 1076.490 | 1169.409 | 312.950 |
| edit_model | 1077.900 | 1166.672 | 321.952 |
| wrap_subtree | 1078.384 | 1177.324 | 326.952 |

## 7. 原生惰性对象可行性实验

独立 crate 使用 rquickjs 0.12.2 的 `JsLifetime` derive、安全 `JsClass` / exotic_get_property，在 `#![forbid(unsafe_code)]` 下成功编译并运行；生产 Cargo.toml/Cargo.lock 未增加宏依赖。这确认不能简单把 unsafe trait 当作接口死路。

但原生类即使设置 Array.prototype，实验结果仍是：

```json
{"array":false,"length":2,"item":"host","arrayPrototype":true}
```

这只证明安全类和访问 hook 能用，**不证明**完整普通对象语义／数组语义、写入／reflection／GC trace 已补齐，也不是 native-vs-Proxy 性能结论。因此没有用此原型替换生产真实数组；下一轮应单独验证 object-only 原位物化与 prototype/descriptor/GC 全套，再考虑数组专用引擎支持。

## 8. 验证、证据与复跑

- workspace all-features lib/tests：**807 passed、0 failed、6 ignored**。
- JS all-features：**67 passed、0 failed、1 ignored**；默认 map 模式 JS：**64 passed、0 failed、1 ignored**。覆盖两种 serde_json map feature 组合。
- runtime all-features lib/tests Clippy `-D warnings`、新 benchmark Clippy、修改文件 rustfmt：通过。
- 无 JS 构建、共享 owner / WASM 依赖边界：通过。benchmark Python 单测 **45 passed**。
- 新增回归：原始 DOM/string buffer 身份、紧凑 map、整个根复用、别名修改、反射／冻结、outer Proxy、toJSON／原型 getter 副作用、整数索引键顺序／浮点归一化、32 seed × 30 次混合修改、输出深度／字节／state 合并预算、旧输入保留与取消清理。
- 没有新增 unsafe，没有删减默认隔离、内存／state／数字／深度验证；未修改原始 moejs harness/corpus。

构建中发现 target 临时构件被清理，已从上一轮带 SHA256 的源码证据重建 before；非 JS 源码与 Cargo.lock 对齐当前工作区。随后发现共用 target 的跨工作区增量产物会误复用，废弃了该组 synthetic 构件（没有计入表），最终前后分别使用**完全独立 target 目录**构建。最终 driver 对所有 binary 指纹做测前／测后核对。过程问题和探索性结果都不冒充正式成绩。

归档：`docs/benchmarks/javascript-shared-2026-10-21/` 包含 freeze / provenance / validation、source before/after、完整构建与测试日志、每轮测量／负载、changes.patch、原生实验源码与 SHA256SUMS。第三方插件／合成 fixture 只留 ignored target，不归档到源码。

```sh
# 先构建本版；对照版使用归档 baseline-source.tar.gz，解压到独立目录。
cargo build --locked --release --target aarch64-apple-darwin \
  --target-dir target/js-shared-after --no-default-features --features javascript \
  --example moejs_bench --example javascript_shared_bench
# 对照构建必须另用 --target-dir target/js-shared-before；新 harness 源码两边相同。
python3 scripts/benchmark_javascript_compare.py --before BEFORE_MOEJS_BENCH \
  --after AFTER_MOEJS_BENCH --seconds 1 --rounds 3 --output NEW_ORIGINAL_RESULTS
python3 scripts/benchmark_javascript_shared.py --before BEFORE_SHARED_BENCH \
  --after AFTER_SHARED_BENCH --seconds 0.5 --rounds 3 --output NEW_SYNTHETIC_RESULTS
python3 scripts/benchmark_javascript_lazy.py --before BEFORE_MOEJS_BENCH \
  --after AFTER_MOEJS_BENCH --seconds 1 --rounds 3 --output NEW_UNREAD_RESULTS
cargo test --locked --release -p restai-gateway-runtime --features javascript \
  --lib large_tree_partial_access_benchmark -- --ignored --nocapture
```

所有输出目录必须是新目录；准备固定上游、插件和 Go harness 的方法沿用 `docs/moejs-benchmark.md`。不要把三种 workload 合并为一个分数。
