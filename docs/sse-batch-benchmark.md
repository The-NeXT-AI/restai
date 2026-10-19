# SSE 已就绪事件有界合批：优化前后与 agentgateway 复测

日期：2026-10-17（Asia/Shanghai）。正式测试开始：2026-10-17T12:38:47+0800。报告生成：2026-10-17T12:57:25+08:00。

## 1. 结论

本次针对长 SSE 跨协议转换的逐事件 HTTP framing 热点，实施“**仅合并当前已就绪事件，不等待未来 token**”。同场三轮中位数：

- 20,000-delta Anthropic → OpenAI 长转换流：29.7 → **71.0 RPS**，吞吐提升 **139.4%（2.39×）**。
- 同一场景完整响应 p50：29.696 → 9.647 ms；网关 CPU/请求：28.949 → 9.409 ms，下降 67.5%。
- 同场 agentgateway v1.6.0 为 35.0 RPS，优化后 restai 是其 **2.03×**。这个已测热点反超，不代表所有协议、功能和生产场景都更快。
- 短 SSE 转换同样受益；定速 SSE 的速度主要由上游等待决定，不能把 burst 提升外推成模型生成速度提升。首文本 TTFT 并非所有项都降低，详见第 6 节。

本报告使用同一批次交错运行的旧/新二进制，不用之前历史报告的旧数字与本轮新数字相除。原历史报告和统计保持不变。

## 2. 实现与边界

- `src/gateway_runtime/src/gateway/engine/body.rs`：新增 `event_batches`，消费当前 parser/filter 已生成的 Vec。多事件连续编码为至多 64 KiB 的 HTTP data frame；不拆分 SSE 事件，不预读 upstream，不添加 timer、queue 或等待凑满的条件。
- `src/kernel/src/codec/sse.rs`：新增 `Event::encode_into`，先验证长度和元数据，再追加与原 `encode` 等价的字节。多个小事件合批时 payload 复制一次；这是有意识的复制/输出 framing 取舍，不能宣传为全链路零拷贝。
- 单个事件（包括超过 64 KiB 的合法事件）继续使用原 scatter/gather 和共享 payload，避免复制大事件；仍受既有 event/plugin expansion 限额约束。因此 64 KiB 是多事件合批上限，不是所有 frame 的无条件上限。
- `src/gateway_runtime/src/gateway/engine/mod.rs`：在转换/过滤输出及 EOF flush 两处采用合批。raw 透传、billing-only 字节保真、16 KiB 输入片段边界、hook 顺序、背压、取消、heartbeat、idle/lifetime timeout 和 admission 不变。
- 没有新增生产依赖、关闭校验、放宽事件上限、换 allocator 或更改 release 配置。`Cargo.toml` / `Cargo.lock` 新旧摘要一致；与冻结快照相比只有四个 Rust 源码/测试文件变化。

## 3. 固定版本、硬件和方法

- Apple M1 Pro，8 核、32 GiB，macOS-27.0.1-arm64-arm-64bit-Mach-O；rustc 1.95.0 (59807616e 2026-04-14)。
- restai 旧/新均以 `cargo build --offline --locked --release --bins` 构建，thin LTO、codegen-units=1、默认 features。先保存旧二进制及完整源码快照，再修改、构建新版本。agentgateway 使用已校验的固定 v1.6.0 官方 ARM64 发行包，未重新选择版本。
- 网关数据面 worker=2，mock/负载器各 GOMAXPROCS=2，独立进程。不是严格等线程/CPU 配额。关闭可选外部观测与日志，只有 mock-only 密钥、单路由，不调用真实模型。
- HTTP/1.1 keep-alive、127.0.0.1、无 TLS。小请求 content=256 B，短流 32 个 delta；burst 为 20,000 个有序 delta / 260,000 B 文本；定速流为 32 段、每段目标等待 10 ms。delta 不等于真实 tokenizer token。
- 每场景/轮次/项目重启，独立 HOME/XDG；项目顺序轮转并反转。每项预热 0.5 秒，短场景每轮计量 3 秒，burst 每轮 8 秒，共 3 轮。小场景并发 1/32，burst 并发 1，paced 并发 32；Direct 设备对照同场运行。
- 每项计时前完整校验文本顺序、finish、DONE、累计 usage，捕获上游请求验证实际协议/模型/消息/token limit/stream。计时期间每响应检查状态、文本数量和结束标志；累计上游计数验证每请求恰好一次上游，且未把 SSE 替换为普通响应。
- closed-loop 固定并发：RPS 包含尾部 drain 和客户端逐响应轻量校验成本；latency 到响应体读完。尤其长流不能用 1000/p50 反推 RPS，或把 RPS 当纯网关理论上限。没有校正 coordinated omission，不是开放到达率/SLO 试验。
- CPU 是预热后网关进程 user+system，macOS Mach ticks 已换算，不含 mock/负载器。RSS 是每 50 ms 采样的窗口 peak。下列值均取三轮各自统计的中位数，p99 未合并 histogram。
- 本轮压测期间未同时执行构建/测试。无 CPU 绑核，后台负载未隔离；不停止用户其他进程，短时间小幅变化应结合轮间范围看待。

正式计量 **144 组，6,244,049 个成功请求，0 错误**；96 次完整语义检查均通过，全部上游计数及流模式一致。另有独立、非计时的 27 次 wire 样本。

| 二进制 | SHA-256 |
|---|---|
| restai | `211a36193a0a215e4230f969d5ad3945de14d60b382727a1b84f8acf5417f130` |
| agentgateway | `6cebe8bd57262edce23a65a376d2f5a27b97cdfef609740642edbe75e1e9c685` |
| restai_before | `4d91c96dd55af41ff2c7011e29fa40db63db49604dac3c71d6b2520ae9ec0492` |
| bench | `6718e4392f12830660f2d969a8b2cc53c37c46ee0d6e90c52524d5403265a18c` |

完整逐文件源码摘要、二进制/harness 摘要、每轮数据、上游计数和语义检查均在原始 JSON 中。

## 4. 全部受控对照结果

RPS 越高越好；变化相对于同场旧 restai；非目标 JSON/raw 路径也列出，不隐藏波动。

| 场景 | 并发 | 优化前 RPS | 优化后 RPS | 变化 | agentgateway RPS | 新版 / agentgateway |
|---|---:|---:|---:|---:|---:|---:|
| 小 JSON 透传 | 1 | 7,228.1 | 7,113.7 | -1.6% | 5,650.2 | 1.26× |
| 小 JSON 透传 | 32 | 33,803.8 | 33,725.7 | -0.2% | 26,991.3 | 1.25× |
| 小 JSON 转换 | 1 | 6,904.1 | 6,685.2 | -3.2% | 5,471.6 | 1.22× |
| 小 JSON 转换 | 32 | 33,364.4 | 33,300.8 | -0.2% | 25,692.2 | 1.30× |
| 短 SSE 透传 | 1 | 6,179.9 | 6,091.4 | -1.4% | 4,499.9 | 1.35× |
| 短 SSE 透传 | 32 | 30,259.3 | 30,187.3 | -0.2% | 20,172.3 | 1.50× |
| 短 SSE 转换 | 1 | 4,660.4 | 5,317.1 | +14.1% | 3,857.8 | 1.38× |
| 短 SSE 转换 | 32 | 17,861.4 | 27,643.7 | +54.8% | 15,451.0 | 1.79× |
| 长 SSE 透传 | 1 | 114.6 | 114.7 | +0.1% | 48.7 | 2.35× |
| 长 SSE 转换 | 1 | 29.7 | 71.0 | +139.4% | 35.0 | 2.03× |
| 定速 SSE 透传 | 32 | 83.1 | 82.3 | -0.9% | 82.9 | 0.99× |
| 定速 SSE 转换 | 32 | 82.8 | 82.8 | -0.0% | 83.4 | 0.99× |

JSON 与 raw 路径没有实施算法优化，表中小幅升降不应归功于 SSE 合批，也不能据此声称严格无回归；本轮没有做统计显著性检验。

### 转换热点的逐轮吞吐范围

| 场景 / 并发 | 旧版 RPS min..max | 新版 RPS min..max | agentgateway RPS min..max |
|---|---:|---:|---:|
| 短 SSE 转换 / 1 | 4,650.5..4,680.7 | 5,199.6..5,319.5 | 3,843.2..3,873.7 |
| 短 SSE 转换 / 32 | 17,707.8..18,257.0 | 27,253.3..27,688.5 | 15,414.6..15,477.8 |
| 长 SSE 转换 / 1 | 28.8..29.7 | 68.9..71.5 | 34.3..35.1 |
| 定速 SSE 转换 / 32 | 82.2..84.1 | 82.5..83.3 | 82.9..83.4 |

## 5. CPU、完整流延迟与内存

| 场景 / 并发 | 项目 | 完整流 p50 ms | p99 ms | 网关 CPU ms/请求 | RSS peak MiB |
|---|---|---:|---:|---:|---:|
| 短 SSE 转换 / 1 | 优化前 | 0.204 | 0.281 | 0.121 | 6.86 |
| 短 SSE 转换 / 1 | 优化后 | 0.179 | 0.250 | 0.089 | 6.91 |
| 短 SSE 转换 / 1 | agentgateway | 0.249 | 0.339 | 0.175 | 27.44 |
| 短 SSE 转换 / 32 | 优化前 | 1.623 | 3.403 | 0.109 | 10.70 |
| 短 SSE 转换 / 32 | 优化后 | 1.181 | 2.069 | 0.071 | 10.33 |
| 短 SSE 转换 / 32 | agentgateway | 2.053 | 3.234 | 0.127 | 32.47 |
| 长 SSE 转换 / 1 | 优化前 | 29.696 | 31.413 | 28.949 | 8.88 |
| 长 SSE 转换 / 1 | 优化后 | 9.647 | 10.283 | 9.409 | 9.00 |
| 长 SSE 转换 / 1 | agentgateway | 24.149 | 25.311 | 24.323 | 35.02 |
| 定速 SSE 转换 / 32 | 优化前 | 386.189 | 394.641 | 1.880 | 8.62 |
| 定速 SSE 转换 / 32 | 优化后 | 383.571 | 392.431 | 1.873 | 8.61 |
| 定速 SSE 转换 / 32 | agentgateway | 383.230 | 392.062 | 2.335 | 30.67 |

### 长转换流的设备成本

| 项目 | mock CPU cores | 负载器 CPU ms/请求（含进程启动） |
|---|---:|---:|
| restai_before | 0.022 | 18.840 |
| restai | 0.045 | 5.793 |
| agentgateway | 0.023 | 5.876 |
| direct | 0.130 | 5.613 |

新版减少输出 framing，也会降低客户端解 HTTP chunk 的工作量，因此吞吐提升含设备侧收益；独立的网关 CPU/请求及完整流延迟同时下降，才是网关热点改善的证据。不同项目仍可有不同 JSON envelope/输出字节数，语义等价不等于执行完全相同的指令。

## 6. 首文本 TTFT：不隐瞒代价

| 场景 / 并发 | 旧 p50 ms | 新 p50 ms | p50 差值 ms | agentgateway p50 ms | 旧 p99 ms | 新 p99 ms | agentgateway p99 ms |
|---|---:|---:|---:|---:|---:|---:|---:|
| 短 SSE 转换 / 1 | 0.189 | 0.178 | -0.011 | 0.245 | 0.268 | 0.248 | 0.332 |
| 短 SSE 转换 / 32 | 1.602 | 1.181 | -0.422 | 2.048 | 3.384 | 2.068 | 3.216 |
| 长 SSE 转换 / 1 | 0.328 | 0.434 | +0.105 | 0.636 | 0.572 | 0.989 | 1.371 |
| 定速 SSE 转换 / 32 | 14.175 | 13.898 | -0.276 | 14.143 | 17.052 | 17.226 | 17.387 |

长转换流首文本 p50 从 0.328 到 0.434 ms（+0.105 ms），因此不能声称所有延迟指标都改善。代码没有人为等待后续 token，但编码当前批次仍要工作；短测量也有调度噪声，不能仅据样本把全部 TTFT 差值归因于某一内部操作。
确定性集成测试让上游在初始文本后阻塞于 semaphore：只有客户端先收到文本才放行剩余事件，验证不会为了凑满 64 KiB 等待下一事件。定速流由上游等待主导，应结合实际用户体验而非 burst 倍数决策。

## 7. 非计时 HTTP/1.1 分块诊断

独立原始 socket 读取并解析 HTTP chunk framing，不以 reqwest read 大小猜测网络分块。每场景每项目 3 次；chunk 不等于 TCP 包、writev 数或 syscall 数。

| 场景 | 项目 | 三次 HTTP chunks | SSE data 事件数（含 DONE） | 最大 HTTP chunk B |
|---|---|---|---:|---:|
| 短 SSE 转换 | restai_before | 36, 36, 36 | 36 | 188 |
| 短 SSE 转换 | restai | 1, 1, 1 | 36 | 6,240 |
| 短 SSE 转换 | agentgateway | 2, 2, 2 | 34 | 7,123 |
| 长 SSE 透传 | restai_before | 48, 28, 56 | 20,004 | 417,792 |
| 长 SSE 透传 | restai | 60, 27, 24 | 20,004 | 417,792 |
| 长 SSE 透传 | agentgateway | 15, 13, 10 | 20,004 | 679,936 |
| 长 SSE 转换 | restai_before | 20004, 20004, 20004 | 20,004 | 189 |
| 长 SSE 转换 | restai | 159, 161, 160 | 20,004 | 23,680 |
| 长 SSE 转换 | agentgateway | 12, 11, 11 | 20,002 | 887,040 |

- 忽略 `created` 时间戳后，三次新旧 SSE 事件序列完全一致，包括 role、内容、顺序、finish、usage、DONE；raw body 与直接上游逐字节一致。
- 长转换流保留全部 20,004 个 data 事件；不是删除/合并语义事件，而是把多个完整事件放在同一 HTTP chunk。新数据最大 chunk 在此 fixture 下约 24 KiB，小于 64 KiB；原始大 chunk 不受合批阈值重分块。
- agentgateway chunk 更少不代表必然更快。这里还存在 JSON 转换/编码、输出大小及运行时差异，本轮没有采集 syscall/profile，不能量化每项成本占比。

## 8. 已执行验收

- 通过：`cargo check --offline --locked --workspace --all-targets`。
- 通过：`cargo clippy --offline --locked --workspace --all-features --all-targets -- -D warnings`。
- 通过：`cargo test --offline --locked --workspace --all-features --all-targets`（含 62 项 gateway 集成测试）。
- 通过：`cargo test --offline --locked --workspace --no-default-features --all-targets`。
- 通过：`cargo test --offline --locked --release --workspace --all-features --all-targets -- --test-threads=1`（首轮并行 Release 在已有 reload 测试监听启动时遇到 Address already in use；该项单独复测和本次串行全量通过；初次失败日志保留）。
- 通过：`cargo fmt --all -- --check`。
- 通过：`python3 -m unittest discover -s scripts -p 'test_*.py'`（33 项）。
- 通过：`python3 scripts/check_shared_boundaries.py`（共享边界与 WASM 依赖图）。
- 通过：`cargo build --offline --locked --release --bins`（旧/新二进制分别冻结，构建成功）。

新增/更新测试覆盖连续编码与旧链编码等价、多行/Unicode/元数据、无效事件不写入目标、64 KiB 边界、单个大事件 payload 指针共享、取消释放、错误终止、完整 wire 事件边界，以及不等待上游后续事件。既有 62 项 gateway 集成测试及生命周期/透传/JS/billing/限额测试也参与完整验收。

## 9. 复现及原始材料

先在修改前保存独立 release 二进制，再在优化源码构建并另存新版。当前本机旧源码快照在 `target/sse-batch-bench/source-before`。仓库保存 before→after 可逆补丁；如需重建旧版，只在独立源码副本逆向应用，勿直接覆盖有用户改动的工作树。不能把同一个新二进制同时传给两个参数。

```sh
python3 scripts/benchmark_gateways.py \
  --bench target/gateway-bench/bench \
  --restai target/sse-batch-bench/restai-after \
  --baseline target/sse-batch-bench/restai-before \
  --agentgateway target/gateway-bench/agentgateway-darwin-arm64 \
  --cases json_small_raw,json_small_convert,sse_small_raw,sse_small_convert,sse_burst_raw,sse_burst_convert,sse_paced_raw,sse_paced_convert \
  --concurrency 1,32 --rounds 3 --duration 3 --burst-duration 8 \
  --provenance target/sse-batch-bench/provenance.json \
  --output target/sse-batch-bench/repeat-unique-name.json
```

- 永久原始数据：[`benchmarks/sse-batching-2026-10-17.json`](benchmarks/sse-batching-2026-10-17.json)。
- 可逆源码补丁：[`benchmarks/sse-batching-2026-10-17.patch`](benchmarks/sse-batching-2026-10-17.patch)。
- 本机配置/进程日志/语义响应/上游捕获：`target/sse-batch-bench/results-artifacts`；wire 原始 HTTP 在 `target/sse-batch-bench/wire-artifacts`。target 为忽略目录，不是其他机器自动具备的测试依赖。
- benchmark 支持独立 `--baseline`，新旧配置与 target 严格相同，并作为独立项目参与轮转顺序；Python 回归测试验证配置一致。

## 10. 尚未证明的事项

未做 Linux/Windows 实机性能、TLS/H2、多租户/多路由、慢读者长时间 RSS soak、开放到达率容量或真实模型延迟测试；没有本轮重测 TensorZero/Helicone 或大 JSON/并发 128。raw/JSON 对照不是对所有未修改路径的数学等价证明。任何第一名、生产容量及全平台无回归结论都超出证据范围。
