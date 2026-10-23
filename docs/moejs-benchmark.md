# restai JavaScript 插件与 moejs：同机 benchmark

测试日期：2026-10-21，Asia/Shanghai。热路径开始：`2026-10-21T17:00:53.289396+08:00`。

## 1. 结论

复用 **moejs 仓库的核心插件 benchmark**：10 个固定 new-api JS 插件、269 个录制调用、完全相同的输入和预期输出，不是比较两份官方机器上的数字。

- 本项目当前的 JS 插件路径**没有达到 moejs 的吞吐**。串行热调用：moejs **6.558 µs**，restai `inline` **26.557 µs**，默认 `isolated` **41.218 µs**；吞吐分别约为对手 **24.7% / 15.9%**。
- 8 worker 热路径：moejs **422,038 hooks/s**，restai `inline` **142,295 hooks/s（33.7%）**，默认 `isolated` **60,682 hooks/s（14.4%）**。
- 每次新建 VM 的补充测试：moejs **41.836 µs/调用**，restai `inline` **838.047 µs**，默认 `isolated` **933.428 µs**。不能把热路径 14 万 hooks/s 当成普通“每请求新建会话”的 RPS。
- 主矩阵 60 组、冷启动 15 组，共 **19,036,537 次计时调用**；所有输出检查通过，无非预期错误。这个调用数包含 fixture 中的预期抛错，不是零异常的成功请求数。
- 桌面宿主未独占。热路径期间 1 分钟 load average **4.78–29.26**（8 个逻辑 CPU）。结果有明显轮间波动，不是稳定生产容量或 SLO；看中位数同时也要看 min–max。

## 2. 固定版本与环境

| 项目 | 本次实测对象 |
| --- | --- |
| restai | HEAD `48f307fc7c8a756e5c5ddf59b793bf9334874075` **加工作区已有修改**；不是纯 HEAD |
| 计量前 restai 源码聚合 SHA256 | `d8285c90e9121d18cc331cfad883c090e88989a86f056ae6961daf63460ec5ab` |
| moejs | `648ef97a3a4cdfbfcc070d4f351e9be6a7a1eb11`；提交时间 `2026-10-21T05:47:31Z` |
| moejs 源码校验 | 从 GitHub 官方 codeload 下载；557 个文件逐一与该提交的 Git blob 对照通过 |
| 测试插件版本 | new-api `474ed66fb14b0de30f82a1729b4f7cf3dab19d63`，10 个文件全部按上游 fetch.sh 的 Git blob 校验 |
| 插件清单 | alibaba、doubao、google、hailuo、jimeng、kling、sora、sunoapi、vertex-ai、vidu |
| 用例数 | 269；实际 fixture 中 **46** 个 expectedError，文档所写 47 与此提交数据不一致 |
| 硬件 | Apple M1 Pro，8 个逻辑 CPU，32 GiB RAM |
| OS | `macOS-27.0.1-arm64-arm-64bit-Mach-O` |
| Rust | `rustc 1.95.0 (59807616e 2026-04-14)` |
| Go | `go version go1.26.9 darwin/arm64` |
| JS 引擎 | restai：rquickjs 0.12.2，依赖源码中的 quickjs-ng 0.15.1；moejs：上述固定提交 |
| 主矩阵 PGO | Go `-pgo=off`；官方 default.pgo 另作独立和配对复测 |

Rust 使用仓库 release profile（thin LTO、codegen-units=1），只启用 `javascript`，裁掉本测试不用的聊天协议和 local-tokenizers；未改引擎、bridge 或 executor。计量期间源文件完整性检查显示：除新增 benchmark 驱动的冷启动/CLI 保护外，生产源码未发生变化。

源码 manifest、构件 SHA256 和上游树在 `benchmarks/moejs-2026-10-21/provenance.json`、`upstream-tree.json`。`restai-source.tar.gz` 保存最终所需源码和 Go harness，`warm-harness-source.tar.gz` 保存正式热路径当时的驱动；`upstream-source.tar.gz` 保存经校验的 moejs 源码包。AGPL 测试插件**不随本仓库归档/分发**，只在忽略的 target 目录，复跑时按固定版本取回。

## 3. 测量口径与不能混淆的差异

### 同一工作负载，不是完全对等的裸引擎 API

- moejs 运行原始 `BenchmarkHookSuite` / `BenchmarkHookSuiteParallel`：原 `bench_test.go`、`fixtures.go`、`engine.go`、`hostutils.go`、`moejs.go` **逐字复制**；只裁掉没有参测的其他引擎注册，并将只参测 moejs 时本就为 false 的 `JSONBoundary` 显式固定为 false。核心 benchmark 源文件的两份 SHA256 一致，没有改造对手热循环。
- restai 经公开 `javascript::install → Registry::filters → Filter::on_response_async` 路径，使用默认内存/stack/timeout/interrupt/context 配置，只分别切换 `execution=inline/isolated`。默认独立 executor 最多 4 条 JS 执行线程；并发 workers 是调用方线程，不是把 executor 偷改为 8/32 条。
- 10 个插件原文不变，只在前面加 benchmark 专用 utils/console shim，后面追加 hooks wrapper 调用其导出函数。crypto/base64 使用本项目标准库；固定时钟、UUID、签名 stub 与上游一致；无外网、真实密钥或付费调用。
- restai 必须把 `hook/path/args` 封装进单个 hook 参数，在 Rust 侧 clone fixture DOM、生成 context、执行有界 Serde↔JS 转换，并导出结果 envelope。moejs 原套件则直接传已解码的 Go 参数，并可惰性导入。**适配器、宿主工具函数、资源预算和调度成本不相同**，已全部包含在本项目数字里，不能把差距全部归因于 QuickJS 解释器。
- 为防止预期抛错毒化整个 restai 会话，wrapper 将插件 throw 捕获为 `ok/message`；所有 expectedError 都逐字比较 message，没有因抛错跳过这些用例或把失败路径当作成功。
- 完整预检比较所有 JSON 输出；按上游 JSONBoundary 约定忽略对象 null 成员差异，数组及其顺序不忽略，数字按 JSON 数值相等。计时循环按上游策略做轻量顶层类型/尺寸及错误 message 检查，不在每次调用做全树比较。

### 运行与统计

- 每组 5 轮，每轮目标 2 秒，按轮旋转/反转引擎顺序；串行执行，不与本任务的编译或其他基准并跑。每组重新启动进程，预热和完整检查在计时外。
- Rust 每个 worker 持有每个插件一个 VM，完整跑完 269 用例循环后才判断结束，避免用例权重偏移；32 worker 为 320 个活跃 VM，但每脚本 32 个，未突破默认每脚本 64 的限制。
- 原始 Go Parallel 会把每个 goroutine 首次取出/创建 runtime 的成本计入计量；restai 每 worker 的完整预检/建 VM 在计时外。对 restai 是一次性暖机优势，不会解释其仍较低的吞吐；没有将其包装成严格对称的调度实验。
- Go Parallel 的 `-cpu=1/8/32` 同时设置 GOMAXPROCS 和默认 benchmark goroutine 数；Rust 为同数调用 OS 线程。未绑核、锁频、控制后台程序或进行 CPU 配额隔离。**32 workers 超过物理机 8 个逻辑 CPU**。
- 表格为各轮统计量中位数，方括号为五轮 min–max，不是置信区间。p50/p99 是各轮分位数的中位数，不是把五轮合并。并发下 `wall_time / calls` 是吞吐倒数，**不能当作单调用延迟**，实际分位数单列。
- 这是微基准，无 HTTP/TLS/SSE 传输，不测 LLM、模型 token/s、端到端网关 RPS、内存上限或完整功能兼容认证。

## 4. 热路径吞吐

单位 hooks/s，越高越好。并行版包含每调用取时和 latency 样本记录；其 1 worker 行不要求与串行套件完全一致。

| 场景 | moejs [min–max] | restai inline [min–max] | restai isolated 默认 [min–max] | inline / moejs | 默认 / moejs |
| --- | ---: | ---: | ---: | ---: | ---: |
| 串行 HookSuite | 152,486 [142,308–153,163] | 37,654 [34,046–37,828] | 24,261 [23,020–25,328] | 24.7% | 15.9% |
| Parallel，1 worker | 112,264 [108,829–113,174] | 37,425 [36,872–37,805] | 24,940 [24,876–25,656] | 33.3% | 22.2% |
| Parallel，8 workers | 422,038 [367,173–539,428] | 142,295 [123,773–147,570] | 60,682 [38,331–64,412] | 33.7% | 14.4% |
| Parallel，32 workers | 382,379 [347,767–476,337] | 108,573 [103,036–114,642] | 52,055 [34,766–74,179] | 28.4% | 13.6% |

串行 HookSuite 单调用均值（各轮均值的中位数）：moejs **6.558 µs**、inline **26.557 µs**、isolated **41.218 µs**；本项目约为对手 **4.05× / 6.29×** 的耗时。

## 5. 并行调用延迟

单位 µs，越低越好。不是吞吐倒数；统计单个调用从准备参数开始，到输出从引擎返回为止，不含其后 shape 校验。

| workers | 实现 | p50 | p99 |
| ---: | --- | ---: | ---: |
| 1 | moejs | 5.542 | 57.958 |
| 1 | restai-inline | 22.500 | 84.959 |
| 1 | restai-isolated | 34.666 | 102.125 |
| 8 | moejs | 6.834 | 127.167 |
| 8 | restai-inline | 40.042 | 259.208 |
| 8 | restai-isolated | 119.208 | 308.417 |
| 32 | moejs | 6.708 | 355.292 |
| 32 | restai-inline | 39.542 | 7888.291 |
| 32 | restai-isolated | 470.917 | 2835.000 |

`inline` 的 32 worker p99 达到约 **7.89 ms**，并非低延迟全面优于默认模式；这是过量 OS 调用线程加后台负载下的实测现象，没有 profile 证据将其唯一归因于某个实现细节。

## 6. 补充：每次新建 VM + 加载插件 + 调用

本节不是原始 HookSuite 热路径，而是用相同 269 用例新增的 `BenchmarkColdPluginCall` 与本项目 `cold` 路径。源码编译/安装在计时外，编译缓存已经暖好；每次都构造新的插件实例并调用一次。单 worker，五轮。

| 实现 | µs/调用 | hooks/s [min–max] | 吞吐 / moejs |
| --- | ---: | ---: | ---: |
| moejs | 41.836 | 23,903 [16,312–24,023] | 100.0% |
| restai-inline | 838.047 | 1,193 [1,186–1,200] | 5.0% |
| restai-isolated | 933.428 | 1,071 [1,025–1,109] | 4.5% |

本项目 cold 计入 filter 构造、VM/标准库初始化、字节码加载、首次调用，以及等待确定性 VM 清理。Go adapter 的 `Close()` 是 no-op，垃圾由 Go GC 回收；GC 的实际成本在循环中发生，但不承诺每次返回前立即销毁。这是两边实际 API 生命周期，不是相同 teardown 语义的裸分配器测试。

restai 生产 Filter 按请求持有会话，所以单 hook 短请求通常更接近 cold，而同一长流多次 hook 才能摊薄初始化开销。此次没有实测“单次新建 VM + 整条多 hook 请求”的 HTTP 吞吐，也没有改为跨请求复用 VM。

## 7. 官方 PGO 对照

额外用固定源码的 `default.pgo` 构建 moejs：

- 独立一批 5×2 秒，PGO-on 串行均值中位数 **7.235 µs**；因不是主矩阵同时间窗口，不能用它和主矩阵 6.558 µs 判定 PGO 退化。
- 随后做相邻交替配对 5 轮，每轮 off/on 顺序反转，各 1 秒：off 中位数 **6.633 µs**，on **6.608 µs**，约 **0.38%** 差别，落在本机噪声内。
- PGO 没有改变本次比较的数量级。不是 PGO 普遍无效的结论，也没有测 PGO 的全部并行矩阵。

保留 `pgo-suite.log`、`pgo-paired.json` 和所有逐轮日志，没有挑更差的 PGO 数字作为对手主成绩。

## 8. 本次未覆盖与下一步

1. 未复现 README 图表中的 100k-token agent 与 8 MiB 图片场景：该固定源码包里没有找到图表的 agent corpus/独立执行入口，不能把核心 HookSuite 称为整张图表。当前本项目 `max_value_bytes` 配置校验上限 16 MiB；图表描述的约 25 MB 输入还超出这个单 hook 输入限制，不能静默缩小负载后声称跑过同场景。
2. 未运行其他对手引擎、test262、微指令套件、Go HostFlow 或内存 footprint；不根据本次输出推论这些成绩。
3. 优化方向只能作为候选：先 profile 冷启动中的 VM/标准库初始化，再 profile 参数/返回值桥接与 `isolated` 线程切换；**本次没有优化引擎或做归因 profiler**。
4. 热路径数字说明当前可达范围，不是生产容量上限；需要专用空载机器、更长轮次与固定 CPU 配额才能做稳定容量结论。

## 9. 复跑与产物

在仓库根目录，用固定源码恢复上游并按上游 fetch.sh 获取测试插件；若 raw 域名不可用，可用 GitHub 官方 Git blob API 按 fetch.sh 指定哈希获取，并再次校验。

```sh
# 上游归档经 557 个 Git blob 对照过，包含固定 commit 的源码，不含测试插件。
mkdir -p target/moejs-benchmark-upstream
tar -xzf docs/benchmarks/moejs-2026-10-21/upstream-source.tar.gz \
  -C target/moejs-benchmark-upstream --strip-components=1
bash target/moejs-benchmark-upstream/bench/testdata/plugins/fetch.sh
python3 scripts/benchmark_moejs.py --prepare

cargo build --locked --release --target aarch64-apple-darwin \
  --no-default-features --features javascript --example moejs_bench
(cd target/moejs-benchmark-go && \
  GOTOOLCHAIN=go1.26.9 go test -c -pgo=off \
  -o ../moejs-benchmark-go.test .)

# 不会覆盖原始结果；复测请明确使用新目录。
python3 scripts/benchmark_moejs.py --run --seconds 2 --rounds 5 \
  --output target/moejs-rerun-warm
python3 scripts/benchmark_moejs.py --run --cold --seconds 2 --rounds 5 \
  --output target/moejs-rerun-cold
python3 -m unittest discover -s scripts -p test_benchmark_moejs.py -v
```

非 macOS ARM64 环境用对应 `--target` 构建并通过 `--restai-binary` 指定可执行文件；Go 可通过 `--go-binary` 指定。

- 驱动：`scripts/benchmark_moejs.py`、`scripts/moejs_benchmark_host.js`、`src/core/examples/moejs_bench.rs`。
- 主数据与审计：`docs/benchmarks/moejs-2026-10-21/`；包含 results.json、summary.csv、rounds.csv、provenance、源码快照及逐组原始日志。
- 冷启动逐组：`docs/benchmarks/moejs-2026-10-21-cold/`。
- 验证：269/269 完整输出检查在两模式及 worker 预检中通过；75 组主/冷调用计量无非预期错误；5 个 Python 单元测试通过；新增 Rust example 的 release Clippy（`-D warnings`）与 rustfmt check 通过；`git diff --check` 通过。未声称运行整个工作区测试。
