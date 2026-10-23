# 按访问惰性桥接：实现、收益与退化

日期：2026-10-21，Asia/Shanghai。基线是上一轮优化后的版本，不是最初未优化版本。本报告不覆盖旧成绩。

## 1. 实现范围

参考固定版本 moejs `648ef97a3a4cdfbfcc070d4f351e9be6a7a1eb11` 的惰性宿主值思路，使用本项目现有 rquickjs 0.12.2 的安全 API 独立实现；没有复制它的 unsafe 引擎内部实现，没有新增依赖或 unsafe。

- 所有 `EngineSession::call` 输入与 context 都接入，包含 JSON、typed Serde 的协议/SSE 输入、过滤器及上下文；不改变公开插件 API。
- **小输入直通**：有界 lookahead 的记账本身不分配；达到 256 个探测项/容器长度提示，或累计约 8 KiB 的字符串/键时，才建立 Rust arena 快照。根字符串没有容器可延迟，仍直接转换。自定义 Serialize 自己仍可能分配。
- **大输入按属性访问转换**：当前容器先有正确的键、数组长度和原型；读到某属性才创建 JS 值，子容器继续惰性。重复读取保持对象身份。小子树（少于 64 arena 节点且少于 4 KiB 编码预算）直接转换，避免层层 Proxy。
- **自适应批量展开**：同一容器读到 4 个不同原始属性后，一次展开剩余值，保留已读取对象身份；写入、删除、属性定义、preventExtensions/freeze/seal 前同样展开当前容器。共享处理器、展开后清空 trap 原型，减少后续开销。
- **保留安全语义**：完整输入与 context 在 hook 执行前共用原字节预算；深度、安全整数校验不延迟，未读非法分支仍拒绝。Rust arena 有所有权，跨 hook 保存不会悬空，JS 修改不写回 Rust，undefined/null 的原样保留规则不变。超时、取消、state+result 预算、后台任务检查、默认 4 线程 executor 未放宽。
- **宿主保留预算**：每 VM 的 arena 容量、字符串/键与保守回调预留单独按 `memory_limit` 限额计量。QuickJS heap 仍有原限额；两者不是合计 RSS 上限。宿主额度不足时丢弃临时 arena、触发 GC、恢复本次输入预算，再走原有直接桥接，既不无界保留也不跳过校验。
- **Proxy 数组修复**：rquickjs 的直接 class 检查不能识别 Proxy 包装的数组。返回值解码及宿主 stringify 现在识别 Proxy 的数组目标，但所有读取仍经原 Proxy，保留用户 trap，length 抛错返回错误而不走 infallible Array::len 的 panic 路径。

这不是端到端零拷贝：完整 Rust 校验/快照仍存在，未修改结果没有像 moejs `HostValue` 那样直接归还宿主子树。显式宿主 json.parse/get、标准库返回值仍走原直接桥接，不把它们描述为全部惰性化。

## 2. 撤回/修正的版本

- 最初所有容器统一惰性、每占位对象多份处理器闭包：原始套件 inline 单轮约 26 → 44 µs，未作为最终实现交付。
- 共享处理器但按层展开：大数组读首项仍展开整层，稀疏访问不够好，改为按属性读取。
- 逐属性版本的数组 splice 在 QuickJS Proxy defineProperty 不变量上失败：修改前展开当前层后，反射、splice/length/delete、冻结、随机操作与 eager 差分测试通过。
- 纯逐属性版本完整 echo 微基准退化约 49%；加入批量展开后仍有约 8.7% 退化，未隐藏该结果。
- 取消释放新增测试曾在 executor 销毁字段的中间时刻检查 Store weak ref，修正为有界等待所有宿主引用释放；没有把失败测试忽略或删除。

## 3. 原始 moejs 套件：同批对照

10 个原插件、269 个 fixture、46 个预期抛错；Rust harness、fixture、Go 二进制不变。优化前二进制 SHA256：`0d23eeb1922f0363c7150eb36633fdb9003013449ee70eaf924582572fed0b96`，即上一轮报告中的 after。

同样 release/ARM64、`--no-default-features --features javascript`，每场景 5 轮、每轮目标 2 秒，前后和 moejs 交替顺序、串行执行。共 **100 组、22,791,378 次计时调用**，全部完整 fixture 预检与循环 shape/error 检查通过。没有计量时编译/跑本任务测试。

| 场景 | 模式 | 上一版 | 本版 | 数值变化 |
| --- | --- | ---: | ---: | ---: |
| 串行热调用 | inline | 25.551 µs | 26.214 µs | +2.6% |
| 串行热调用 | isolated | 40.011 µs | 43.041 µs | +7.6% |
| 8 worker 吞吐 | inline | 140,772/s | 155,502/s | +10.5% |
| 8 worker 吞吐 | isolated | 60,505/s | 60,443/s | -0.1% |
| 32 worker 吞吐 | inline | 119,847/s | 131,845/s | +10.0% |
| 32 worker 吞吐 | isolated | 71,009/s | 55,112/s | -22.4% |
| 每次新建 VM 并调用 | inline | 793.628 µs | 847.937 µs | +6.8% |
| 每次新建 VM 并调用 | isolated | 918.995 µs | 972.385 µs | +5.8% |

耗时越低越好、吞吐越高越好。表为各轮统计量的中位数，不是合并样本。并发 ns/op 为吞吐倒数，不是单调用延迟。

同批 moejs 串行 **6.492 µs**、8 worker **416,521/s**、冷实例 **42.785 µs**。本版仍未追平。

**原始套件没有稳定提升**：串行、冷启动和 32 worker isolated 有退化。输入 packet 最大约 2.1 KiB、最多 74 个 JSON 值节点，适合小对象直通；不应将并发个别场景增长归因于大对象惰性桥接。新增 lookahead/初始化有成本，线程调度与噪声也影响结果。8 逻辑 CPU 宿主的 load average 为 **18.84–58.83**，并非独占；不将小幅变化或任一轮当作统计显著收益，也不删除异常慢轮次。

## 4. 独立大型未读分支：公开插件 API

新增可复跑驱动 `scripts/benchmark_javascript_lazy.py`。它保持插件、hook/path/args、expected/error 不变，只在 packet 上额外放入不被 adapter/插件读取的 `__lazy_unread` 分支（512 条带文本和 metadata 的记录）。仍使用同一个未修改的 Rust public Filter benchmark，计时内仍有原 input clone、包装、context、调度及结果转换。

**这是额外合成压测，不是原始 moejs fixture 的新成绩，也没有把它当作 moejs 对照。** augmented JSON/第三方脚本仅保存在 ignored target 下，未归档到源码/docs。

3 轮、每轮目标 1 秒、前后顺序交替，12 组、23,672 次调用，全部 269 项/46 预期抛错验证通过：

| 模式 | 上一版耗时 | 本版耗时 | 耗时变化 |
| --- | ---: | ---: | ---: |
| inline | 694.845 µs | 416.044 µs | -40.1% |
| isolated | 703.534 µs | 445.276 µs | -36.7% |

## 5. 内部桥接微基准与原有微基准

内部微基准：同一个进程测试构件里的 eager/adaptive 实现，512 条 messages，每项含文本和 metadata；5 轮交替，每轮预热 20 次、计量 200 次。包含输入桥接、JS 调用、结果桥接，不是 HTTP/公开 Filter 吞吐。原始 5 轮均保存在 bridge-micro.json。

| 访问方式 | eager | adaptive | 耗时变化 |
| --- | ---: | ---: | ---: |
| 完全不读大对象 | 483.828 µs | 220.881 µs | -54.3% |
| 只读 model | 502.533 µs | 240.541 µs | -52.1% |
| 只读首条消息内容 | 503.874 µs | 240.150 µs | -52.3% |
| 完整返回整棵树 | 1109.412 µs | 1205.969 µs | +8.7% |

原有 `javascript_bench` 也按前后、两种模式交替执行 3 次，保留每次内部 7 组样本；明细见 existing-micro.json。256 KiB 单个大字符串的 no-op 不会得到树结构稀疏读取的同等收益，因为完整字节校验与 Rust 快照复制仍要做。调用线程 allocation counter 不含 executor 和 QuickJS C heap，不用于声称全进程分配下降。

## 6. 验证与改动边界

- 冻结最终生产源码后的完整 workspace all-features lib/tests：**798 passed、0 failed、6 ignored**（5 个原忽略项 + 新增显式微基准）。
- all-features JS 定向：**58 passed、0 failed、1 ignored**；新增微基准另外以 release/ignored 显式执行并通过。
- runtime all-features lib/tests Clippy `-D warnings`、修改 Rust 文件 rustfmt check：通过。
- 无 JS 构建、共享实现 owner/WASM 依赖图检查：通过。
- benchmark 脚本 Python 单测：**43 passed**，包含新增合成驱动 3 项测试。
- 新回归覆盖按访问次数、数组身份、JSON 输出/typed enum/字段顺序、反射/toJSON、写入/冻结、20 个 seed 的随机数组修改、旧快照保留、宿主预算回退/回收/销毁、取消释放。
- 仅修改本轮相关 JS 模块、增加惰性桥接与测试、增加独立压测脚本和说明；保留工作区其他未提交改动。source/before、source/after、changes.patch、构件与 fixture SHA256、全部轮次日志和 audit.json 已归档。

## 7. 复跑

```sh
cargo build --locked --release --target aarch64-apple-darwin \
  --no-default-features --features javascript --example moejs_bench --example javascript_bench
python3 scripts/benchmark_javascript_compare.py \
  --before target/js-lazy-2026-10-21/before-moejs_bench \
  --seconds 2 --rounds 5 --output target/js-lazy-rerun
python3 scripts/benchmark_javascript_lazy.py \
  --before target/js-lazy-2026-10-21/before-moejs_bench \
  --seconds 1 --rounds 3 --output target/js-lazy-synthetic-rerun
cargo test --locked --release -p restai-gateway-runtime --features javascript \
  --lib large_tree_partial_access_benchmark -- --ignored --nocapture
```

输出目录必须不存在。归档位置：`docs/benchmarks/javascript-lazy-2026-10-21/`。不要把本报告的合成/内部微基准与原始套件混合成一个分数。

## 后续：共享所有权与输出方向

以上保留为上一轮实现／测量记录，不覆盖历史成绩。后续针对请求／响应 JSON 增加原始 DOM 所有权共享及未读输出子树复用，见 [javascript-shared-optimization.md](javascript-shared-optimization.md)；generic typed/context 路径仍使用本报告的 arena 实现。
