# restai 与热门 Rust AI 网关：同机 benchmark
测试日期：2026-10-17（Asia/Shanghai）。主测试开始：2026-10-17T09:50:56+0800。报告生成：2026-10-17T10:09:11+08:00。

## 结论的准确范围
这是**相同本机 mock、原生 ARM64 二进制、关闭可选外部观测/缓存的产品路径对比**，不是官方跑分拼接，也不是 Rust 语言之间的比较。数字只代表下列版本、配置和负载；按场景判断，不宣布一个项目在所有场景绝对最快。
短请求看吞吐和尾延迟；长 burst 看整流处理和 CPU；定速 SSE 看首文本和实际出字节奏。严格协议校验不通过的场景不排名，不能把拒绝/截断/省略结束标记当作高吞吐。
本轮观察：**restai 在短 JSON 与短 SSE 上领先（相对 agentgateway 约 1.22× / 1.63×），且已测场景的进程内存较低；但长跨协议 burst 是 agentgateway 更快（约 1.18×），定速流基本持平。** 大请求受 mock 容量影响，提高上游并行度后 restai 直通吞吐中位数领先；大包转换则 agentgateway 的中位数略高，但轮间波动明显，不能据此宣称稳定的赢家。

## 1. 候选筛选与固定版本
| 项目 | GitHub stars（2026-10-17 查询） | 测试版本 | 许可证及状态 |
|---|---|---|---|
| TensorZero | 11,711 | 2026.6.0 / `62eb8f63e8ec62018d70420dbf1a8c5d1c026315` | Apache-2.0；查询时仓库 archived=true |
| agentgateway | 5,373 | v1.6.0（2026-10-02 发布） | Apache-2.0；查询时未归档，仍有近期提交 |
| Helicone AI Gateway | 636 | v0.2.0-beta.30（2025-07-21 发布） | 被测发行包 LICENSE 为 Apache-2.0；当前主分支 LICENSE 已是 GPL-3.0 |
| restai | 本地项目 | 0.1.0；完整源码摘要见下 | 本地默认 release 构建 |

热度来源是 GitHub 官方 API 的 stargazers_count，不代表维护质量。TensorZero 已归档；Helicone 主分支最后推送时间为 2025-11-21，且被测发行包并非当前 HEAD。测试结论不可直接外推到未测试提交。
另检查了 Vllora（原 LangDB，811 stars），整体为 ELv2 source-available，内部 llm crate 的 Apache-2.0 不能代表整个网关，因此不纳入严格开源对比。Plano（7,089 stars）列入调研，但未在本次原生 macOS 可运行矩阵中测试，不能给它排名。

## 2. 硬件、构建与运行配置
- Apple M1 Pro，8 核，32 GiB；macOS-27.0.1-arm64-arm-64bit-Mach-O。无 CPU 绑核或系统级 CPU 限额。
- rustc 1.95.0 (59807616e 2026-04-14)；压测器：go version go1.27.1 darwin/arm64。
- restai：重新从当前源码 `cargo build --offline --locked --release --bins`；thin LTO、codegen-units=1，默认三协议及 JS feature，但没有 JS/filter/billing 路由。测试使用冻结的源码及二进制快照。
- TensorZero：未经修改的固定源码，`cargo build --locked --profile performance -p gateway -j 4`；与其官方 Dockerfile 一致的 fat LTO、codegen-units=1。没有把初次普通 release 预检数据混入正式结果。构建时提示可选 TypeScript bundle 校验缺少 tsc，该检查未执行；Rust 网关优化构建成功。
- agentgateway、Helicone：官方 macOS ARM64 发行包；agentgateway 按官方 .sha256 校验，Helicone 按 GitHub release asset digest 校验。没有用 Debug 或容器二进制混测。
- 数据面 worker=2：restai 配置 workers，agentgateway 配置 workerThreads，Helicone/TensorZero 配置 TOKIO_WORKER_THREADS。这些不是严格等线程/等 CPU 配额：控制面、日志、blocking offload 等额外线程仍可能存在。
- 每个场景每轮每个网关均重启并使用独立 HOME/XDG/配置；日志 off。没有真实密钥，只有 mock-only；不调用真实模型或付费 API。网关及 mock 只监听 loopback。
- restai admission 提升至 4096、编码 body 预算 1 GiB，避免默认配额限制并发；每次仅配置一条路由。TensorZero observability=false、无数据库；agentgateway admin/stats/readiness 监听关闭；Helicone features=none、无 cache-store/限流。保留各产品必需的解析、模型路由、协议处理及内部统计职责。
- 负载器与 mock 为独立 Go 标准库进程，主批次各 GOMAXPROCS=2（大请求补测的 mock=4）；正式计量期间没有同时编译其他基准项目。后台系统负载未隔离，不修改或终止用户其他程序。

二进制 SHA-256：
| 二进制 | SHA-256 |
|---|---|
| restai | `4d91c96dd55af41ff2c7011e29fa40db63db49604dac3c71d6b2520ae9ec0492` |
| agentgateway | `6cebe8bd57262edce23a65a376d2f5a27b97cdfef609740642edbe75e1e9c685` |
| Helicone | `978360cec6177a0a28dec4de331726c0f08540918f895ffb64b09392142c053a` |
| TensorZero | `46bfca8be32f7893ccd44b855234f0dcf367db3d0a4f3638f84f513c956c71d7` |
| bench | `6718e4392f12830660f2d969a8b2cc53c37c46ee0d6e90c52524d5403265a18c` |

restai 源码清单聚合摘要：`c7ee36a130cd982e1ca6a3af6a10f5c002203658c0cb436d067fa7c391669dd8`。逐文件摘要随原始 JSON 保存，完整源码快照保留在本机 target/gateway-bench/restai-source。

## 3. 方法与正确性
1. 客户端统一 OpenAI Chat Completions。raw 为 OpenAI 上游，convert 为 Anthropic 上游再转回 OpenAI。供应商/模型前缀按产品要求不同；消息、token limit、stream、上游模型和实际输出语义一致。
2. HTTP/1.1、keep-alive、127.0.0.1；不使用 TLS、响应压缩或外部网络 RTT。请求 content=256 B 或 256 KiB，另有 JSON envelope。普通响应固定 hello world；即时小流为 32 个文本 delta；burst 为 20,000 个带序号 delta（260,000 B 文本）；定速流 32 段，每段目标等待 10 ms。delta 不是模型 tokenizer token。
3. 每项预热 0.5 秒后计量，主测试固定并发 32（三轮×3 秒），burst 固定并发 1（三轮×8 秒）；另对小 JSON 和小 SSE 转换补测并发 1/128。以轮次/场景旋转并反转项目顺序，报告取三轮中位数，不挑最好的一轮。
4. 这是 closed-loop 固定并发模型：到截止时间停止发新请求，等待已发请求完成，RPS 分母包含尾部 drain。不是开放到达率/最大容量/SLO 实验，未校正 coordinated omission；不能把这些 p99 当作真实生产过载 p99。
   客户端 latency 计到响应体读完，之后的轻量校验不计入该请求 latency，但会占用下一次请求发出前的 closed-loop 周期；因此 RPS 包含客户端校验/循环成本，不等于 1000 / p50_ms。长 burst 的客户端扫描工作更明显，应结合完整流 p50 和独立网关 CPU 判断，不用 RPS 宣称网关理论上限。
5. 每次正式场景先完整解析 JSON/SSE，校验逐字文本/顺序、finish、[DONE] 和 usage；独立捕获实际上游请求，校验路径、协议、模型、消息、max_tokens 和 stream。计时期间仅做轻量状态、JSON/文本、SSE 数量及结束标记检查，避免把客户端全量 JSON 解析作为主要瓶颈。
6. mock 为所有项目做同样 json.Valid；通过原子计数核对每个成功请求恰有一次实际上游请求，并检查上游流模式未改变。因此没有缓存命中、隐式重试或用 SSE 聚合替代 JSON 混入这批等价样本。抓包式请求保存只在不计时校验启用。
7. 网关 CPU 来自 proc_pid_rusage user+system，Mach tick 经 mach_timebase_info 换算，与 time.process_time busy-loop 校准误差小于 1%；CPU 采样窗口在预热之后，不包含 mock/负载器。RSS 每 50 ms 采样，表格为三轮各自窗口 peak 的中位数，不是全生命周期峰值或泄漏测试。
8. 延迟为客户端端到端，不是单独网关内核耗时；p99 为三轮各自 p99 的中位数，未合并 histogram。首文本 TTFT 是客户端第一次看到文本，非响应头/role/heartbeat。Direct 是客户端直接请求 OpenAI mock 的实验设备对照；转换路径也用 OpenAI Direct 观察客户端侧基线，不能拿它相减获得精确 Anthropic 转换开销。

正式计量共 **216 组，8,648,602 个成功请求（含 Direct 对照），0 个计时请求错误**；完整语义检查 189 次通过、21 次被筛除（均为下述 Helicone SSE 场景）。所有已计量组上游计数及流模式一致。

### Helicone SSE 兼容边界，不作性能输赢
被测 v0.2.0-beta.30 的 /ai/chat/completions 路径会重编码流，raw/convert 的响应均未包含 [DONE]。转换场景 usage 的输入、输出分别出现在不同事件中，末个 usage 为 prompt_tokens=0、completion_tokens=32，而本基准要求 OpenAI 风格末尾累计 usage=5/32。其文本及 finish 可以到达，不能据此称整个流完全失败；但不满足本基准严格等价输出，故所有 SSE 单元格标“—”，不以 0 RPS 处罚，也不偷偷放宽规则加入排名。原始响应及诊断可在各次 artifacts 中复查。

## 4. 主测试：并发 32 吞吐（RPS，越高越好）
| 场景 | restai | agentgateway | TensorZero | Helicone | restai / 最快已测对手 |
|---|---|---|---|---|---|
| json_small_raw | 33,891.8 | 27,844.3 | 18,188.4 | 21,998.6 | 1.22×（agentgateway） |
| json_small_convert | 34,300.0 | 26,462.0 | 18,137.4 | 22,046.3 | 1.30×（agentgateway） |
| json_large_raw | 3,932.5 | 3,924.9 | 2,756.0 | 3,783.6 | 1.00×（agentgateway） |
| json_large_convert | 3,770.5 | 3,823.3 | 2,765.4 | 3,802.4 | 0.99×（agentgateway） |
| sse_small_raw | 31,345.5 | 19,193.1 | 6,283.4 | — | 1.63×（agentgateway） |
| sse_small_convert | 18,208.5 | 14,578.1 | 6,667.1 | — | 1.25×（agentgateway） |

注意：主测试 256 KiB 的 Direct 约 4,000 RPS，mock 接近 2 CPU cores；该行存在上游容量瓶颈，不能据接近的 RPS 推断 restai/agentgateway/Helicone 达到相同网关极限。见第 6 节提高 mock 并行度的补测。
小/大 JSON 指请求 content 为 256 B / 256 KiB。这里测的是相同服务语义下各产品路径：restai 原始路径刻意少做 SSE/DOM 工作，其他网关可有规范化/统计成本；不能把差距全归因于 HTTP 转发内核。

### 尾延迟：并发 32 的 p99（ms，越低越好）
| 场景 | restai | agentgateway | TensorZero | Helicone |
|---|---|---|---|---|
| json_small_raw | 1.626 | 1.839 | 2.743 | 2.240 |
| json_small_convert | 1.542 | 1.914 | 2.761 | 2.211 |
| json_large_raw | 20.661 | 20.639 | 18.178 | 20.299 |
| json_large_convert | 21.821 | 20.976 | 18.310 | 20.506 |
| sse_small_raw | 1.800 | 2.505 | 8.482 | — |
| sse_small_convert | 2.638 | 3.378 | 7.949 | — |

原始 JSON 中含每轮各项延迟、样本数及吞吐范围，系统背景负载造成的孤立尾部波动不等于稳定的架构结论。

## 5. SSE burst 与定速流
| 场景 | 并发 | restai RPS | agentgateway RPS | TensorZero RPS | Helicone RPS | restai / 最快已测对手 |
|---|---|---|---|---|---|---|
| sse_burst_raw | 1 | 115.4 | 49.7 | 9.8 | — | 2.32×（agentgateway） |
| sse_burst_convert | 1 | 29.6 | 34.9 | 9.5 | — | 0.85×（agentgateway） |
| sse_paced_raw | 32 | 83.7 | 82.6 | 83.5 | — | 1.00×（TensorZero） |
| sse_paced_convert | 32 | 83.7 | 83.1 | 82.9 | — | 1.01×（agentgateway） |

| 场景 | 项目 | 完整流 p50 ms | 首文本 p50 ms | CPU ms/请求 | RSS peak MiB |
|---|---|---|---|---|---|
| sse_burst_raw | restai | 3.933 | 0.452 | 1.979 | 8.6 |
| sse_burst_raw | agentgateway | 15.391 | 0.597 | 15.946 | 32.5 |
| sse_burst_raw | TensorZero | 95.893 | 0.668 | 145.415 | 109.4 |
| sse_burst_convert | restai | 29.846 | 0.340 | 28.968 | 9.5 |
| sse_burst_convert | agentgateway | 24.240 | 0.749 | 24.431 | 34.9 |
| sse_burst_convert | TensorZero | 97.810 | 0.660 | 139.403 | 90.6 |
| sse_paced_convert | restai | 381.450 | 14.018 | 1.909 | 8.6 |
| sse_paced_convert | agentgateway | 385.164 | 13.300 | 2.405 | 30.8 |
| sse_paced_convert | TensorZero | 387.055 | 13.156 | 2.710 | 43.8 |

定速流的上游等待支配端到端时间；相近 RPS 不能证明网关内部成本相同，也不应把 burst 的加速倍数宣传成真实模型出字加速。burst p99 的样本数量相对少，不以此作生产尾延迟保证。

## 6. 代表性 CPU 与内存
| 场景（并发32） | 项目 | 网关 CPU ms/请求 | RSS peak MiB |
|---|---|---|---|
| json_small_raw | restai | 0.051 | 10.4 |
| json_small_raw | agentgateway | 0.071 | 31.7 |
| json_small_raw | TensorZero | 0.107 | 41.8 |
| json_small_raw | Helicone | 0.107 | 30.4 |
| json_large_raw | restai | 0.242 | 53.0 |
| json_large_raw | agentgateway | 0.408 | 75.7 |
| json_large_raw | TensorZero | 0.719 | 140.3 |
| json_large_raw | Helicone | 0.478 | 86.5 |
| sse_small_convert | restai | 0.108 | 10.5 |
| sse_small_convert | agentgateway | 0.134 | 32.7 |
| sse_small_convert | TensorZero | 0.297 | 44.7 |

没有启用外部观测/落库仍不代表产品内部职责完全相同；进程 RSS 还包含分配器、运行时、连接池等。这里只比较这些被测配置，不是等功能组件逐行剥离后的基准。

### 256 KiB：提高上游并行度后的独立补测
针对主测试设备瓶颈，将 mock 的 GOMAXPROCS 从 2 提高为 4；网关 worker=2、负载器=2、并发32、每轮3秒及请求语义保持不变。各项目依然共享同一个 mock 配置，三轮交错。下面是独立批次，不与主测试跨配置混算中位数。
| 场景 | Direct RPS | restai RPS | agentgateway RPS | TensorZero RPS | Helicone RPS |
|---|---|---|---|---|---|
| json_large_raw | 6,994.9 | 5,703.8 | 5,152.6 | 2,685.8 | 4,585.3 |
| json_large_convert | 6,095.9 | 4,098.3 | 4,351.5 | 2,347.6 | 3,977.3 |

| 场景 | 项目 | 网关 CPU ms/请求 | mock CPU cores | 负载器 CPU cores |
|---|---|---|---|---|
| json_large_raw | restai | 0.253 | 3.34 | 1.48 |
| json_large_raw | agentgateway | 0.377 | 3.23 | 1.32 |
| json_large_raw | TensorZero | 0.723 | 1.75 | 0.76 |
| json_large_raw | Helicone | 0.439 | 2.84 | 1.08 |
| json_large_convert | restai | 0.460 | 2.61 | 1.00 |
| json_large_convert | agentgateway | 0.419 | 2.80 | 1.01 |
| json_large_convert | TensorZero | 0.755 | 1.64 | 0.72 |
| json_large_convert | Helicone | 0.470 | 2.58 | 0.94 |

| 场景 | 项目 | 三轮 RPS 最低 | 三轮 RPS 最高 | p99 中位 ms |
|---|---|---|---|---|
| json_large_raw | restai | 4,739.3 | 5,707.7 | 13.646 |
| json_large_raw | agentgateway | 5,141.6 | 5,161.2 | 12.313 |
| json_large_raw | TensorZero | 2,069.7 | 2,687.3 | 18.854 |
| json_large_raw | Helicone | 4,521.0 | 4,591.8 | 10.833 |
| json_large_convert | restai | 3,395.6 | 4,465.1 | 24.342 |
| json_large_convert | agentgateway | 4,119.5 | 4,423.7 | 16.952 |
| json_large_convert | TensorZero | 2,230.1 | 2,460.9 | 22.452 |
| json_large_convert | Helicone | 3,647.2 | 4,027.1 | 14.332 |

大包转换 restai 约 3,396–4,465 RPS，而 agentgateway 约 4,120–4,424 RPS；这些区间重叠，restai 首轮尾延迟也较高。只报告中位数差异与波动，不把约 6% 的中位数差距当作显著/稳定性能优势，仍需隔离机器、多机压测及更长运行确认。
即便提高 mock 并行度，也仍是同机争用，不把本表当作独立上游机器上的绝对最大容量。原始 JSON 保留每轮 Direct/网关/mock/负载器指标，便于判断是否仍受设备限制。

## 7. 并发补测：1 与 128
| 场景 | 并发 | restai RPS | agentgateway RPS | TensorZero RPS | Helicone RPS |
|---|---|---|---|---|---|
| json_small_raw | 1 | 7,265.7 | 5,763.4 | 4,495.1 | 4,881.4 |
| json_small_raw | 128 | 35,301.2 | 29,186.7 | 18,225.1 | 22,463.5 |
| sse_small_convert | 1 | 4,808.4 | 4,015.9 | 2,192.6 | — |
| sse_small_convert | 128 | 18,565.5 | 15,708.4 | 6,316.5 | — |

补测为独立三轮，不将不同并发/不同批次混成一个总 RPS。超过固定并发的过载处理、公平排队、慢客户端和连接抖动未在这里验收。

## 8. 压测器余量与波动
| Direct 场景 | RPS | mock CPU cores | 负载器 CPU cores（含启动） |
|---|---|---|---|
| json_small_raw | 70,517.2 | 1.67 | 1.95 |
| json_small_convert | 70,154.3 | 1.68 | 1.96 |
| json_large_raw | 4,009.9 | 1.91 | 0.69 |
| json_large_convert | 4,021.2 | 1.92 | 0.69 |
| sse_small_raw | 51,592.2 | 1.64 | 1.96 |
| sse_small_convert | 51,645.3 | 1.65 | 1.96 |

Direct 只能证明该实验组合的可达吞吐，不证明每条网关路径没有额外的客户端/网络栈瓶颈。mock/负载器与网关同机竞争资源，CPU 没有绑核；高并发结果不能外推为独立压测机上的绝对容量。
主测试系统 load average 开始 [2.2578125, 2.6025390625, 4.947265625]，结束 [2.30322265625, 3.19775390625, 4.314453125]。完整每轮 loadavg、RPS min/max、客户端及 mock CPU 记录在原始数据。

## 9. 复现与产物
本仓库新增独立 mock/负载器及编排脚本，不修改生产网关代码：
```sh
# 在仓库根目录，使用本机 Go 和 Rust；第三方二进制路径可替换
mkdir -p target/gateway-bench
cargo build --locked --release --bins
go build -trimpath -o target/gateway-bench/bench scripts/gateway_bench.go
cp target/release/restai target/gateway-bench/restai
python3 scripts/benchmark_gateways.py \
  --bench target/gateway-bench/bench \
  --restai target/gateway-bench/restai \
  --agentgateway target/gateway-bench/agentgateway-darwin-arm64 \
  --helicone target/gateway-bench/helicone-dist/ai-gateway-aarch64-apple-darwin/ai-gateway \
  --tensorzero target/gateway-bench/tensorzero-performance \
  --concurrency 32 --rounds 3 --duration 3 --burst-duration 8 \
  --provenance target/gateway-bench/provenance.json \
  --output target/gateway-bench/reproduce.json
# 补测 --cases json_small_raw,sse_small_convert --concurrency 1,128
python3 -m unittest discover -s scripts -p "test_*.py"
go test -race scripts/gateway_bench.go scripts/gateway_bench_test.go
go vet scripts/gateway_bench.go scripts/gateway_bench_test.go
```
第三方获取信息、原生官方发行 URL、版本和摘要在下列附带 JSON 的 main.metadata.provenance 中；首次准备可从官方 release 下载同名包，TensorZero 按上面的固定提交源码构建。脚本自身不自动下载、不安装系统依赖，也不会读取用户真实模型 API 密钥。
主结果、并发及大请求补测完整原始数据：`docs/benchmarks/rust-gateways-2026-10-17.json`；本机原始配置、日志、完整响应和上游请求捕获：`target/gateway-bench/results-artifacts/` 与 `target/gateway-bench/concurrency-artifacts/`、`target/gateway-bench/large-upstream-artifacts/`。target 被 gitignore，删除后不会保留，永久 JSON 已另存至 docs。预检数据均未混入正式结果。
额外的大请求设备瓶颈补测参数为 --cases json_large_raw,json_large_convert --concurrency 32 --mock-workers 4 --rounds 3 --duration 3，结果保存独立 JSON，不覆盖主批次。
验证：32 项 Python 测试、Go fixture 测试（含 race）、Go vet、Python py_compile 和 cargo fmt 检查通过；restai release 与 TensorZero performance 构建成功；没有运行第三方完整测试套件，也没有在本轮重跑 restai 全量 Rust 单元/集成测试。

## 10. 未验证，不能宣传的结论
- Linux epoll / AVX2、Windows IOCP、多机/多 NUMA、容器、TLS/H2/H3、真实模型/真实公网。
- 开放模型的最大可持续 RPS、给定 SLO 的过载极限、慢读/慢写、错误重试、负载均衡、缓存收益、多租户配额、真实鉴权、持久化观测、长期 RSS soak。
- “所有 Rust AI 网关里最快”或“生产一定快 N 倍”。本报告仅按固定版本/配置/场景陈述可复现观察。

## 11. 后续解释：为什么长 SSE 转换仍落后（2026-10-17）

后续只做非计时网络分块诊断，未修改生产代码，也没有覆盖前文计时数据。仍使用相同 SHA-256 的冻结二进制及 mock，原始 HTTP/1.1 接收并解码，完整校验文本顺序、usage、finish 与 [DONE]。每个单元格是一次 wire 样本，分块数量可能随网络分片变化，不是产品常数。

| 转换流 | restai HTTP chunks | agentgateway HTTP chunks |
|---|---:|---:|
| 32 段文本 | 36 | 2 |
| 20,000 段文本 | 20,004 | 10 |

长转换流 restai 的 decoded payload 为 3,700,550 B，agentgateway 为 4,400,327 B；后者不是因为发更少的文本或省略结束而更快，完整语义均通过。SSE data event 数分别为 20,004 / 20,002，协议外壳事件略有不同，文本 delta 均为 20,000 段。HTTP chunk 数不等于 TCP 包、socket write 或系统调用次数，不能把分块倍率当作吞吐倍率。

源码对应关系：

- restai `src/gateway_runtime/src/gateway/engine/mod.rs` 的 `stream_body`：按 buffer_size（默认16 KiB）解析输入批次，但在输出阶段 `for event in pending.drain(..) { yield Frame::data(event.encode()?.into()); }`，是逐事件输出 HTTP body frame。
- agentgateway v1.6.0 `crates/llm/src/parse/transform.rs`：`try_decode` 循环处理当前缓冲区可解码事件，多个事件追加到同一个 encode_buffer，然后用一个 `Frame::data` 输出。不是等待整条流结束再返回。
- restai 的 OpenAI encoder 虽然缓存固定 JSON 前缀，仍然为每个文本事件构造输出 Vec/Bytes；通用事件层还有 encoded_len 校验和 SSE framing。SIMD、借用解析和融合转换解决了部分成本，不等于消除了每事件分配、HTTP frame 和发送/接收端处理成本。agentgateway 也有每事件解析/序列化，不能据此推断其“零分配”。

原计时批次网关 CPU/请求中位数为 restai 28.968 ms、agentgateway 24.431 ms；负载器 CPU/请求（包含进程启动）中位数分别约 18.760 ms、5.866 ms。因此瓶颈候选不只 JSON codec，还包括两万个小 HTTP chunks 带来的整条链路成本。不同进程 CPU 与墙钟可以重叠，不能直接相加当作端到端耗时。

原批次首文本 p50 为 restai 0.340 ms、agentgateway 0.749 ms，而整流 p50 为 restai 29.846 ms、agentgateway 24.240 ms。这与更积极逐事件输出和较大批次输出的取舍一致，但不能仅据此推断所有实际模型下都存在相同延迟取舍。

**已确认：输出批次粒度不同。尚未确认：它在约18%吞吐差距中的精确因果占比。** 本轮没有做 CPU flamegraph 或只改变输出合批的受控 A/B，不能声称全部差距已经归因。

优先验证方向是在不等待后续上游数据、不加定时器、不破坏背压/取消/状态校验的前提下，将同批已就绪事件做有界合并输出，再使用同一固定 fixture 交错 A/B，检查吞吐、网关/客户端CPU、首文本、HTTP chunks 和完整语义。不是继续仅按 SIMD 微基准优化，也不是关闭正确性保护换取数字。

原始 wire 在本机 `target/gateway-bench/why-burst-20261017-103554/`，诊断摘要已永久加入 `docs/benchmarks/rust-gateways-2026-10-17.json` 的 `burst_diagnostic` 字段。


## 后续优化复测（2026-10-17）

本页保留优化前历史批次，不重写上述跑分。已落地“只合并当前已就绪 SSE 事件”的有界输出优化；独立旧/新同场三轮长转换流 29.7 → 71.0 RPS，同场 agentgateway 35.0 RPS。完整实现、TTFT 取舍和原始数据见 [SSE 合批复测报告](sse-batch-benchmark.md)。
