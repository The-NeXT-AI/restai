# restai 与 Respan Gateway：同机实测 benchmark

测试日期：2026-10-21（Asia/Shanghai）。正式开始：`2026-10-21T14:29:33+0800`。

## 1. 结论与适用范围

这是两个固定版本在**同一台机器、同一个 loopback mock、同一负载器、原生 release 构建**上的产品请求路径对比，不是拼接官方数字，也不是所有 API 的兼容认证。

- **环境警告**：正式样本中的宿主 1 分钟 load average 范围 **5.61–65.97**（8 逻辑 CPU），有明显后台负载。复测未消除这一噪声，故这些结果**不应直接用作稳定容量、生产 SLO 或对外性能承诺**。这是桌面环境样本，不是空载/独占 CPU 的硬件上限；吞吐和尾延迟必须结合轮间区间、五轮复测和 CPU/请求解读。
- 小 JSON / 32 delta SSE、并发 32，restai 默认吞吐为 **Respan 标准协议路径**的 **1.34×–4.83×**；开启路由、trace、usage 的 restai 为 **1.62×–4.20×**。四个场景分别列出，不把比值平均成万能分数。
- 独立五轮复测另有 **60 组、60 次完整语义校验、5,792,737 次成功请求、0 错误**，见第 7a 节。两批数据分别保留，不以复测替换较差样本。
- 另测了 Respan 明确配置的原字节 passthrough：**45 组、45 次完整语义校验、1,578,133 次成功请求、0 错误**。它不做聊天协议归一化/跨协议转换，单列第 9a 节，不与标准 Respan 路径混为一个档位。
- **不能忽略对手的轻量路径**：passthrough 批次小 JSON / 小 SSE 的 restai 吞吐分别为 Respan 的 **1.33× / 1.37×**；长 burst 纯透传 **0.99×**，基本持平。不能用标准路径的多倍差距代表 Respan 所有运行方式。
- 长 burst、定速流、大请求、并发 1/128、CPU 和内存见下表。定速流受上游输出节奏控制，RPS 接近不代表网关内核成本相同。
- **不是严格功能等价的内核微基准**：Respan 标准 CLI 始终执行请求历史、usage 和路由；restai 默认可关闭，故额外给出 restai +观测档，但该档并没有复刻 Respan 的全部历史记录职责。
- 正式共 **264 组计量、120 次完整语义校验、7,934,332 个成功请求、0 个计时错误**；所有组均验证单次上游调用及相同流模式。预检、暖机和启动测试不计入成功请求总数。

## 2. 版本、硬件与来源

| 项目 | 本次固定对象 |
| --- | --- |
| restai | 0.1.0；HEAD `48f307fc7c8a756e5c5ddf59b793bf9334874075` **加测试开始时的工作区改动**，不是单纯这个 commit |
| restai 源码聚合 SHA256 | `e4ab179e00c18614101ed053924c152ab00b5b0a369e38f208ea2c6b5a137b53`；逐文件 manifest 随 provenance 保存 |
| Respan Gateway | 0.2.0；`7cf775d0ac22efcee7bcbabb1a9e72245824ad95`，源码未修改 |
| 对手提交时间 | 2026-10-21 06:28:59 +08:00；GitHub main 查询与 clone 一致 |
| 硬件 | Apple M1 Pro，8 个逻辑 CPU，32 GiB RAM |
| 操作系统 | `macOS-27.0.1-arm64-arm-64bit-Mach-O` |
| Rust | `rustc 1.95.0 (59807616e 2026-04-14)`，两者相同 |
| 负载器 | `go version go1.24.4 darwin/arm64`，独立 Go 标准库 HTTP 客户端和 mock |
| Python | `Python 3.13.1` |

两边均使用各自 Cargo.lock 和仓库 release profile（thin LTO、codegen-units=1）。restai 使用默认 feature（含 JS 与 local-tokenizers，但未配置脚本或 tokenizer），`strip=true`；Respan 不修改 feature/profile，使用原始 build.rs 的 UI placeholder，未构建前端 assets，运行时 `ui=false`。**二进制大小是这两个具体构件，不是相同裁剪条件的生产包大小对比。**首次下载依赖的网络耗时不作产品构建速度评分。

Respan 没有在本次源码中发现可直接复用的 benchmark 套件；以本仓库现有 fixture/loadgen 为共同测试设备，并公开它的固定语义、成本和限制。第三方功能结论来自固定源码及其文档；没有通过 README 宣称就当作已经实测。

二进制 SHA256：

| 构件 | SHA256 |
| --- | --- |
| restai | `f1089d3df987f0b8ba1ce3c48da509ce0ea663fb9592acf63b1f628dcb344f12` |
| restai_observed | `f1089d3df987f0b8ba1ce3c48da509ce0ea663fb9592acf63b1f628dcb344f12` |
| respan | `b279e31a90ec70f05bb13b6a5f1574a824ef903e2537ed0e17e0cfcfcceab7df` |
| bench | `529ca25f032a4d33ffda4094351ff2a0978697d0a0cfd739bf7bee4386a03b11` |

## 3. 配置和测量方法

| 项目 | 共同约束 / 差异 |
| --- | --- |
| 网络 | HTTP/1.1 keepalive；下游和上游均 127.0.0.1；无 TLS/压缩/外网 RTT |
| worker | 网关网络 worker=2；mock GOMAXPROCS=4；负载器 GOMAXPROCS=2 |
| 主矩阵 | JSON / 小 SSE 并发 1,32,128；每组 3 轮，每轮先暖机 0.5 秒，再测 3.0 秒 |
| burst | 每流 20,000 个编号文本 delta；并发 1；3 轮 × 6.0 秒 |
| 定速流 | 每流 32 个文本 delta，每段目标等待 10 ms；并发 32；3 轮 × 3.0 秒 |
| 模型/密钥 | 合成 mock-model / mock-only；无真实供应商或付费调用；独立 HOME/XDG、环境 allowlist、空 .env 阻止向父目录发现真实凭据 |
| restai 默认 | 固定路由；observability=false；admission 4096，buffer body 总预算 1 GiB，避免默认配额限制测试并发 |
| restai +观测 | 同一二进制；一个 deployment 的模型路由、指标、trace_context=true、usage=true；不启用账户扣费或文件 exporter |
| Respan | 一 provider；openai-chat 客户端格式；log=off、ui=false、listings=false、Responses state=false、network.proxy=false；无 MCP/tool loop/外部 trace；仍保留无法通过标准配置关闭的历史/usage/路由插件 |

- 客户端始终为 OpenAI Chat Completions。`raw` 仅指**同协议**：OpenAI→OpenAI；Respan 标准格式路径仍解析/编码，不意味着原字节透传。`convert` 为 OpenAI→Anthropic Messages→OpenAI。
- 小请求 content 为 256 B，大请求为 262,144 B，另有 envelope；**大 JSON 是大输入，不是大响应**。普通响应固定 `hello world`，usage=5/2。流式 content 为 `hello ` ×32；burst 为编号内容，共 260,000 B 文本。delta 数不等于真实 tokenizer token。
- 每场景每轮每产品重启、独立配置，轮转/反转执行顺序。三个正式网关档位共用同一个 mock。正式计量不与编译或其他基准并行；未终止用户后台程序，未绑核、锁频或施加系统级 CPU 配额。2 worker 不等于全进程最多 2 线程/2 核。
- 完整校验在计时前进行：逐字文本/顺序、finish、[DONE]、usage，以及捕获的上游路径、模型、消息、输出 cap、stream。计量期做较轻的状态/JSON/SSE文本数及末尾标记校验，避免完整解析压测器成为主要瓶颈。
- mock 原子计数对照成功+失败请求数，防止缓存、隐式重试、JSON 偷换 SSE；正式结果全部匹配。被拒绝或缺输出的场景不列为高性能成功。
- RPS 是 closed-loop 固定并发、完成 drain 包含在分母；不是开放到达率、最大容量或固定 SLO 可承载 RPS。未校正 coordinated omission。
- latency 从请求发出计至响应体读取完毕，不含随后轻量检查；RPS 包含这些检查与下一次发请求前的循环成本。因此 burst RPS 也受客户端扫描成本影响，不等于网关极限。
- TTFT 是客户端首个文本字节观测，不是响应头/role/heartbeat，也不是 tokenizer 或真实模型首 token。定速流约 10 ms 的上游等待保留在数据内。
- 所有表格为**各轮统计量的中位数**，不是挑最好的一轮；p99 是每轮 p99 的中位数，不是合并所有 histogram。方括号是轮间 min–max，不是置信区间。3 轮短样本不足以证明统计显著性。
- CPU 为 proc_pid_rusage 的网关 user+system，Mach tick 校准比例 `4.166666666666666e-08` 秒/tick；不含 mock/loadgen。校准 busy-loop：process_time=0.496971s，rusage=0.496960s。RSS 每 50ms 采样，报告每轮窗口 peak 的中位数；不是全生命周期峰值或泄漏检验。

## 4. 主矩阵：并发 32 吞吐

RPS 越高越好；区间显示 3 轮最小值和最大值。Direct 为客户端直接请求 OpenAI mock 的测试设备对照，转换场景也仍是 OpenAI，**不能相减来精确计算 Anthropic 转换开销**。

| 场景 | Direct RPS | restai 默认 RPS [min–max] | restai +观测 RPS | Respan RPS [min–max] | 默认 / Respan | +观测 / Respan |
| --- | --- | --- | --- | --- | --- | --- |
| 小 JSON，同协议 | 48,136.5 | 25,340.9 [20,757.2–27,224.6] | 23,716.2 | 14,518.3 [14,256.0–16,000.6] | 1.75× | 1.63× |
| 小 JSON，跨协议 | 49,919.3 | 18,734.7 [17,703.7–20,350.0] | 22,529.9 | 13,944.7 [12,841.1–15,131.1] | 1.34× | 1.62× |
| 256 KiB 输入，同协议 | 1,789.0 | 1,823.5 [1,802.0–2,542.3] | 1,864.1 | 1,879.4 [1,652.1–2,048.6] | 0.97× | 0.99× |
| 256 KiB 输入，跨协议 | 2,682.2 | 1,872.9 [1,031.1–2,201.3] | 2,160.2 | 1,691.4 [782.0–1,800.9] | 1.11× | 1.28× |
| 32 delta SSE，同协议 | 35,487.8 | 20,496.9 [20,277.3–22,935.7] | 17,818.3 | 4,246.4 [2,387.0–5,054.6] | 4.83× | 4.20× |
| 32 delta SSE，跨协议 | 39,560.9 | 16,159.5 [15,798.5–18,693.8] | 17,752.1 | 6,292.6 [6,215.5–6,710.8] | 2.57× | 2.82× |

### 4a. 输出语义和实际响应体大小

下表是客户端读取的 payload 字节，不含 HTTP headers/chunk framing。文本、usage 和结束状态相同，不要求不同产品生成完全相同的 JSON 字段顺序、ID 或空白。SSE 事件数指 data JSON 事件，不包含 [DONE]；32 文本 delta 为 35 个 JSON 事件，20,000 delta 为 20,003 个。

| 场景 | Direct B/请求 | restai B/请求 | Respan B/请求 |
| --- | --- | --- | --- |
| 小 JSON，同协议 | 261 | 261 | 261 |
| 小 JSON，跨协议 | 261 | 256 | 256 |
| 32 delta SSE，同协议 | 6,319 | 6,319 | 6,319 |
| 32 delta SSE，跨协议 | 6,319 | 6,240 | 6,144 |
| 20,000 delta burst，同协议 | 3,740,565 | 3,740,565 | 3,740,565 |
| 20,000 delta burst，跨协议 | 3,740,565 | 3,700,550 | 3,640,550 |

## 5. 并发 32：端到端延迟（ms，越低越好）

| 场景 | restai p50 | restai p95 | restai p99 | +观测 p99 | Respan p50 | Respan p95 | Respan p99 |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 小 JSON，同协议 | 1.118 | 2.166 | 3.709 | 3.661 | 2.043 | 3.310 | 5.133 |
| 小 JSON，跨协议 | 1.545 | 2.919 | 5.271 | 3.612 | 2.059 | 3.623 | 6.203 |
| 256 KiB 输入，同协议 | 11.769 | 50.027 | 76.820 | 85.288 | 13.700 | 41.427 | 67.140 |
| 256 KiB 输入，跨协议 | 12.549 | 43.195 | 92.451 | 62.505 | 14.654 | 47.269 | 102.755 |
| 32 delta SSE，同协议 | 1.331 | 2.849 | 4.778 | 5.727 | 7.158 | 12.241 | 16.769 |
| 32 delta SSE，跨协议 | 1.705 | 3.180 | 5.072 | 4.637 | 4.778 | 6.984 | 9.352 |

## 6. 并发 32：网关 CPU 与 RSS

CPU 单位 ms/成功请求，RSS 单位 MiB；均越低越好，但职责不同，不能视为同等内核微基准。

| 场景 | restai CPU | +观测 CPU | Respan CPU | restai RSS | +观测 RSS | Respan RSS |
| --- | --- | --- | --- | --- | --- | --- |
| 小 JSON，同协议 | 0.064 | 0.068 | 0.124 | 13.1 | 13.6 | 21.4 |
| 小 JSON，跨协议 | 0.073 | 0.076 | 0.125 | 13.1 | 13.4 | 21.4 |
| 256 KiB 输入，同协议 | 0.302 | 0.311 | 0.746 | 63.5 | 60.7 | 165.2 |
| 256 KiB 输入，跨协议 | 0.503 | 0.525 | 0.710 | 71.6 | 70.2 | 171.8 |
| 32 delta SSE，同协议 | 0.072 | 0.081 | 0.413 | 13.2 | 13.5 | 21.9 |
| 32 delta SSE，跨协议 | 0.097 | 0.103 | 0.290 | 13.4 | 13.7 | 22.2 |

## 7. 并发扩展：1 与 128

完整的并发 32 见前表；每组 3 轮。+观测的所有统计也随 CSV/JSON 提供。

| 并发 | 场景 | restai RPS [min–max] | Respan RPS [min–max] | 比值 | restai p99 ms | Respan p99 ms |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | 小 JSON，同协议 | 4,939.6 [4,876.9–5,872.9] | 3,755.4 [3,670.0–3,781.3] | 1.32× | 0.327 | 0.462 |
| 1 | 小 JSON，跨协议 | 5,050.1 [5,009.2–5,312.6] | 3,571.6 [3,462.6–3,704.5] | 1.41× | 0.353 | 0.538 |
| 1 | 256 KiB 输入，同协议 | 511.3 [489.9–567.9] | 453.9 [426.0–464.9] | 1.13× | 4.882 | 2.947 |
| 1 | 256 KiB 输入，跨协议 | 459.0 [429.8–497.7] | 468.6 [414.4–485.1] | 0.98× | 8.541 | 2.833 |
| 1 | 32 delta SSE，同协议 | 3,991.8 [3,826.1–4,600.6] | 1,518.8 [889.1–1,617.2] | 2.63× | 0.567 | 1.971 |
| 1 | 32 delta SSE，跨协议 | 3,620.6 [3,479.9–3,685.7] | 2,063.9 [1,794.2–2,133.1] | 1.75× | 0.771 | 0.829 |
| 128 | 小 JSON，同协议 | 24,438.9 [23,919.2–28,339.8] | 14,423.4 [13,080.0–15,102.7] | 1.69× | 13.734 | 16.201 |
| 128 | 小 JSON，跨协议 | 19,733.0 [18,346.1–20,356.0] | 14,956.4 [14,721.4–15,765.8] | 1.32× | 21.048 | 14.909 |
| 128 | 256 KiB 输入，同协议 | 2,088.0 [1,904.5–2,543.5] | 1,973.9 [1,599.3–2,089.8] | 1.06× | 338.400 | 364.838 |
| 128 | 256 KiB 输入，跨协议 | 1,791.9 [699.8–2,226.1] | 1,635.8 [1,493.4–1,996.6] | 1.10× | 398.659 | 442.993 |
| 128 | 32 delta SSE，同协议 | 19,188.6 [18,600.7–22,055.2] | 4,452.9 [3,542.1–5,167.2] | 4.31× | 19.246 | 93.475 |
| 128 | 32 delta SSE，跨协议 | 17,809.0 [15,621.0–20,574.7] | 6,303.5 [6,083.9–6,540.2] | 2.83× | 16.045 | 46.874 |

## 7a. 独立复测：四个核心场景、并发 32

主矩阵结束后串行执行；每组 5 轮，每轮 0.5 秒暖机 + 5 秒计量，只运行 Direct/restai 默认/Respan，轮转并反转顺序。没有同时编译或跑另一批基准。依然未隔离宿主后台负载；不是把桌面环境变成独占性能实验。

| 场景 | restai RPS [min–max] | Respan RPS [min–max] | 比值 | restai p99 ms | Respan p99 ms | restai CPU ms/请求 | Respan CPU ms/请求 |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 小 JSON，同协议 | 19,979.0 [10,845.8–26,081.9] | 13,660.5 [4,178.1–15,188.4] | 1.46× | 5.991 | 7.997 | 0.068 | 0.126 |
| 小 JSON，跨协议 | 15,516.9 [12,865.5–24,122.7] | 12,352.7 [8,340.7–14,666.8] | 1.26× | 10.157 | 8.453 | 0.074 | 0.125 |
| 32 delta SSE，同协议 | 12,710.4 [4,848.1–17,745.2] | 3,400.5 [1,673.6–4,291.6] | 3.74× | 13.307 | 25.032 | 0.081 | 0.449 |
| 32 delta SSE，跨协议 | 16,999.4 [11,758.5–18,217.3] | 6,501.4 [4,885.4–6,534.5] | 2.61× | 5.204 | 9.751 | 0.098 | 0.293 |

复测中的小 JSON 跨协议 p99 仍有不利样本，不能宣称 restai 尾延迟全面更低；按表逐项判断。宿主 load average 包含可运行及等待任务，不是 CPU 使用率，数值高只说明本次实验没有独占/稳定负载条件。

部分主矩阵行中 +观测档的 RPS 高于默认档，不能推论观测会加速程序：两档并非同一时间测量，而且路由职责和后台调度不同。请同时比较 CPU/请求、Direct 波动、各轮范围及上述复测；没有做统计显著性保证。

## 8. 长 SSE burst：每流 20,000 个编号文本 delta

并发 1。完整流 p50 与网关 CPU 比仅看 RPS 更能解释成本；客户端收集后检查长流有额外成本。对手每轮该场景仅几十个请求，所列 p99 是小样本顺序统计量，不是可靠的生产尾延迟估计；逐轮样本数见原始数据。

| 场景 | 产品 | RPS [min–max] | 完整流 p50 ms | 完整流 p99 ms | 首文本 p50 ms | CPU ms/请求 | RSS MiB |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 20,000 delta burst，同协议 | Direct | 106.3 [106.3–106.7] | 2.250 | 3.479 | 0.269 | — | — |
| 20,000 delta burst，同协议 | restai 默认 | 85.4 [85.3–87.0] | 4.400 | 7.000 | 0.641 | 2.334 | 10.9 |
| 20,000 delta burst，同协议 | restai +观测 | 87.7 [85.8–88.1] | 4.362 | 5.848 | 0.652 | 3.724 | 11.6 |
| 20,000 delta burst，同协议 | Respan | 7.2 [7.2–7.2] | 131.182 | 134.266 | 0.773 | 136.493 | 21.0 |
| 20,000 delta burst，跨协议 | Direct | 106.6 [106.3–107.4] | 2.234 | 3.469 | 0.280 | — | — |
| 20,000 delta burst，跨协议 | restai 默认 | 50.7 [44.6–50.8] | 13.046 | 14.420 | 0.759 | 12.622 | 11.1 |
| 20,000 delta burst，跨协议 | restai +观测 | 48.6 [44.2–49.1] | 13.779 | 16.238 | 0.792 | 13.348 | 11.6 |
| 20,000 delta burst，跨协议 | Respan | 10.0 [9.6–10.0] | 93.441 | 97.463 | 0.720 | 98.467 | 24.5 |

## 9. 定速 SSE：每段目标等待 10ms

并发 32，每流 32 段。上游时间主导，因此不按几百分点以内的 RPS 波动宣告性能赢家。

| 场景 | 产品 | RPS | 首文本 p50 ms | 首文本 p99 ms | 完整流 p50 ms | 完整流 p99 ms | CPU ms/请求 | RSS MiB |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 10 ms 定速 SSE，同协议 | Direct | 82.9 | 11.518 | 16.101 | 377.610 | 397.154 | — | — |
| 10 ms 定速 SSE，同协议 | restai 默认 | 87.0 | 13.660 | 17.283 | 366.539 | 379.158 | 1.469 | 11.6 |
| 10 ms 定速 SSE，同协议 | restai +观测 | 87.3 | 14.223 | 16.458 | 364.005 | 379.908 | 1.525 | 11.9 |
| 10 ms 定速 SSE，同协议 | Respan | 86.9 | 12.037 | 15.003 | 363.122 | 402.527 | 2.424 | 18.6 |
| 10 ms 定速 SSE，跨协议 | Direct | 86.3 | 11.569 | 15.084 | 367.016 | 391.130 | — | — |
| 10 ms 定速 SSE，跨协议 | restai 默认 | 85.9 | 13.550 | 16.505 | 362.287 | 390.252 | 1.630 | 11.6 |
| 10 ms 定速 SSE，跨协议 | restai +观测 | 86.7 | 13.713 | 16.026 | 366.747 | 379.707 | 1.694 | 11.8 |
| 10 ms 定速 SSE，跨协议 | Respan | 87.5 | 12.229 | 15.855 | 359.637 | 389.423 | 2.372 | 18.7 |

## 9a. Respan 轻量原字节 passthrough 对照

单独一批，同协议五个场景；Direct/restai 默认/Respan passthrough，各 3 轮。普通并发 32，burst 并发 1。除入口/上游格式切到 passthrough 和原路径转发所需的 workload URL 前缀，沿用标准 Respan 的关 UI/日志/目录/状态/外部 trace 配置；**不是修改第三方源码绕过插件**。相同语义校验与上游计数全部通过。该模式不解析 model 进行同等聊天选路、归一化 usage 或跨协议转换，不能拿它作为 convert 对照。

| 场景 | restai RPS [min–max] | Respan passthrough RPS [min–max] | 比值 | restai p99 ms | passthrough p99 ms | restai CPU ms/请求 | passthrough CPU ms/请求 | restai RSS MiB | passthrough RSS MiB |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 小 JSON，同协议 | 26,065.7 [24,806.7–27,331.5] | 19,631.7 [18,413.8–19,999.6] | 1.33× | 2.671 | 2.892 | 0.063 | 0.097 | 13.4 | 20.7 |
| 256 KiB 输入，同协议 | 2,630.1 [2,527.4–2,698.7] | 2,523.9 [2,319.8–2,693.7] | 1.04× | 46.137 | 51.413 | 0.286 | 0.363 | 62.5 | 84.8 |
| 32 delta SSE，同协议 | 22,612.7 [22,471.7–22,690.6] | 16,563.9 [14,785.8–18,530.3] | 1.37× | 3.360 | 4.240 | 0.069 | 0.107 | 13.1 | 20.6 |
| 20,000 delta burst，同协议 | 83.6 [68.1–86.2] | 84.2 [76.9–85.7] | 0.99× | 7.895 | 6.944 | 2.251 | 3.016 | 10.9 | 20.1 |
| 10 ms 定速 SSE，同协议 | 87.6 [86.6–88.1] | 86.7 [85.6–88.2] | 1.01× | 390.087 | 393.985 | 1.394 | 1.721 | 11.6 | 18.1 |

本表应使用同一批 restai 对照，不将主矩阵某一时间的默认路径数值与另一时间的 passthrough 做精确差值分解。标准路径和 passthrough 的差距也不是单独一项插件的成本，未做 ablation/profiling。

## 10. 测试设备容量与上游瓶颈

下表是并发 32 的进程 CPU 核当量（CPU秒/墙钟秒），不是 CPU 使用率百分比。大请求若 mock 接近其 4 核上限或 loadgen 接近 2 核上限，就不能把接近的 RPS 当作网关上限。未做完全隔离，主机其他任务也可能抢占。

| 场景 | Direct mock cores | restai mock cores | Respan mock cores | Direct loadgen cores | restai loadgen cores | Respan loadgen cores |
| --- | --- | --- | --- | --- | --- | --- |
| 小 JSON，同协议 | 2.14 | 1.28 | 1.01 | 1.76 | 1.23 | 0.90 |
| 小 JSON，跨协议 | 2.24 | 0.95 | 0.96 | 1.80 | 0.98 | 0.86 |
| 256 KiB 输入，同协议 | 2.30 | 2.57 | 2.52 | 0.45 | 0.47 | 0.45 |
| 256 KiB 输入，跨协议 | 3.38 | 2.45 | 2.33 | 0.66 | 0.48 | 0.44 |
| 32 delta SSE，同协议 | 1.95 | 1.36 | 0.37 | 1.73 | 1.36 | 0.59 |
| 32 delta SSE，跨协议 | 2.26 | 1.12 | 0.55 | 1.89 | 1.13 | 0.82 |

## 11. 进程启动与构件大小

各 7 个新进程，轮流反转顺序；操作系统文件缓存已暖，不是重启机器冷启动。TCP 每 1ms 探测；“首成功”还包含实际请求和语义检查。RSS 在首请求结束 200ms 后读取，不是空进程内存。不要用这些值代表有真实模型目录/MCP/远端连通性检查的生产就绪时间。

| 产品 | 原始 binary MiB | TCP listen 中位数 [min–max] ms | 首成功中位数 [min–max] ms | 首请求后 RSS MiB |
| --- | --- | --- | --- | --- |
| restai 默认 | 14.3 | 7.786 [7.305–12.286] | 18.509 [16.620–23.069] | 7.5 |
| Respan | 19.1 | 15.084 [11.959–21.544] | 25.175 [21.639–32.878] | 14.3 |

## 12. 能力与架构差异（源码审查，非性能实测）

下表区分“产品内建”“示例/扩展”“有限实现”；有功能不等于本轮已经测过。第三方依据为固定 commit 的 README、docs/configuration.md、docs/vendors.md、格式 crate README 和配置/组合源码。源码快照随数据交付。

| 维度 | restai 当前工作区 | Respan 固定提交 |
| --- | --- | --- |
| 主体架构 | kernel + gateway_runtime + CLI/embed/client_embed；纯协议与原生引擎分层 | transport-neutral core + typed kinds + wires + formats + plugins + vendor crates |
| 常见聊天协议 | Chat / Responses / Anthropic / Gemini GenerateContent；另有 Gemini Interactions 有限转换 | Chat / Responses / Anthropic / Gemini GenerateContent；未知 native 字段保留或跨格式拒绝 |
| 同协议聊天数据路径 | 满足条件时保留 Bytes，按需扫描/切片改写 | 标准 conversation-http 路径读入 typed events 并重新编码；另有专门 passthrough/proxy 路径 |
| 跨协议 SSE | SIMD/借用/融合 transcode，输出 buffer chain | typed event/filter/encoder 管线，通用插件组合 |
| 供应商预设 | 以协议和配置 endpoint 为主；兼容 API 可配置，不把协议数当供应商数 | 文档列出 17 个命名 vendor 预设（5 Green、12 Yellow），Green/Yellow 是对手自己的真实 API 验证分级，本轮未独立复验 |
| 路由 | 显式部署、weighted、自定义选择器、进程内共享容量/RPM/TPM/熔断 | 精确/glob/provider-model/catalog；first/cheapest/fastest/weighted/random、fallback/retry/hedge |
| 重试策略 | 发送前可选备用；不自动重放已 dispatch 的付费推理 | 支持显式路由重试、回退、hedged race；可能产生多个供应商调用 |
| 认证/多租户配额 | 内建 tenant/key 授权、GCRA、并发、TPM/日月预算 | 内建客户端 key/admin/tool 权限；优先级/公平 admission 见 examples，未在标准配置中发现同级原生租户 RPM/TPM 体系 |
| 资金与定价 | 本机持久 escrow/journal、精确十进制计价、unknown 冻结；不是分布式资金中心 | 内建每调用 usage 定价；预付费 wallet 在 examples/billing.rs 为内存扩展示例，不等同持久资金账本 |
| Web UI / 请求历史 | 无同等级内建 Web UI；metrics、trace、报告/日志 | 内建 UI/admin API、默认最多 1000 完成请求历史；关闭 UI 不移除 recorder |
| 外部 trace | W3C trace + 报告/有界导出，由宿主/文件接后端；无自带 OTLP 网络客户端 | 内建可选 Respan trace 插件与 per-call pricing |
| MCP 工具 | HTTP Streamable MCP、只读预授权、有界 tool loop；不前置聚合 MCP/stdio | MCP HTTP/stdio、聚合 /mcp、tool loop、工具 key/OAuth 与命名 tool vendor 集成 |
| 实时语音 | 原生 OpenAI Realtime/Gemini Live/Responses WS；不跨厂商实时协议转换 | OpenAI Realtime ⇄ Gemini Live 跨协议，含有限音频转换；Responses WS 原生 relay |
| 多模态 | 图片/音频/视频/embeddings/rerank 原生及有限跨协议、S3 媒体、有明确计费边界 | images/speech/transcription/embedding/video、OpenAI Videos/Gemini Veo，其他 API 可 passthrough |
| Token counting | 上游官方 count 路径 + 可选本地 HF tokenizer/template；明确不是资金上界证明 | 未在本次标准配置/API 文档中发现等价内建本地 tokenizer；未知 endpoint 可经 passthrough 转发，不等于统一计数 |
| 扩展与嵌入 | Rust + 有界 QuickJS；服务端 embed 和纯客户端 Rust/WASM/C ABI | 公共 Rust plugin API、App::router() Axum 嵌入、Python 包装；没据此声称不存在其他扩展可能 |
| 热重载 | 代际快照；在途请求保留旧策略/许可 | SIGHUP/admin API/watch；在途请求结束于旧配置 |

这里没有进行上述 MCP、WS、媒体、鉴权、计费、WASM、UI 的跨项目性能比较，也没有验证所有供应商真实 API。不要把聊天 mock 数字延伸到这些产品功能。

## 13. 如何解读差距、优先补齐什么

1. **低开销聊天数据面**：使用主矩阵、CPU/请求和 +观测档评估。restai 的选择性解析和同协议 Bytes 路径、Respan 的通用 typed event/插件/历史记录路径是源码可观察的差异；这只能解释可能方向，**不是做过 profiling 后的定量归因**。
2. **真实出字体验**：优先看定速流 TTFT / 完整流时间，而不是把即时 mock 的多倍 RPS 说成用户回答快同样倍数。
3. **产品集成**：Respan 的命名 vendors、UI/admin、MCP 聚合/stdio/OAuth、路由 retry/hedge、跨厂商实时协议是明显差异；restai 可按需求优先补齐，但重试/hedge 必须考虑重复计费，不应为了对齐功能破坏当前账务边界。
4. **受控计费接入与客户端嵌入**：restai 的本机持久资金/配额和纯客户端内核是当前设计差异；不能据此声称已经具备多节点强一致商业计费平台。
5. **下一轮更强证据**：Linux ARM/x86、固定 CPU 配额、HTTPS/H2、开放到达率/SLO 曲线、混合内容/工具参数、限流/计费组合、慢客户端、取消、10–60 分钟稳定性与 profiling。它们是未做的工作，不填造数字。

## 14. 原始数据、审计与复现

主要交付位于 `docs/benchmarks/`：

- `respan-2026-10-21.json`：全部逐轮计量、语义检查、配置/二进制/源码 provenance、汇总。
- `respan-2026-10-21-summary.csv` / `respan-2026-10-21-rounds.csv`：三批数据的汇总和逐轮可分析表，`suite` 区分 formal / confirmation / passthrough。
- `respan-2026-10-21-audit.json`：重算校验、完整轮次断言、成功请求数、相对变化。
- `respan-2026-10-21-passthrough.json`：同协议轻量 passthrough 对照；配置和独立 wrapper 在 evidence 内。
- `respan-2026-10-21-confirmation.json`：独立五轮复测的全部原始数据、校验和汇总。
- `respan-2026-10-21-startup.json`：7 次新进程启动原始数据。
- `respan-2026-10-21-provenance.json`：源码 manifest、二进制大小/hash、环境、回归测试日志索引。
- `respan-2026-10-21-evidence.tar.gz`：正式配置/日志、完整语义响应/上游 capture、预检、启动及回归测试、临时审计/报告生成器和压测源码。
- `respan-2026-10-21-restai-source.tar.gz` / `respan-2026-10-21-upstream-source.tar.gz`：当前源码与固定第三方源码快照（不含真实凭据/运行数据）。第三方许可证保留于其原始归档。

本次改动只增加 benchmark 支持/检查及报告；没有修改网关实现来针对对手调优。构建/运行示例：

```sh
# 仓库根目录；复测旧工作区请先在独立目录解压相应源码快照。
cargo build --offline --locked --release --bins --target-dir target/respan-repro/restai
# 对手源码固定在 7cf775d0ac22efcee7bcbabb1a9e72245824ad95
cargo +1.95.0 build --locked --release -p respan-gateway \
  --manifest-path target/respan-repro/upstream/Cargo.toml \
  --target-dir target/respan-repro/respan

go build -o target/respan-repro/bench scripts/gateway_bench.go
python3 -B scripts/benchmark_gateways.py \
  --bench target/respan-repro/bench \
  --restai target/respan-repro/restai/release/restai \
  --restai-observed target/respan-repro/restai/release/restai \
  --respan target/respan-repro/respan/release/respan-gateway \
  --output target/respan-repro/results.json \
  --concurrency 1,32,128 --rounds 3 --duration 3 --burst-duration 6 \
  --workers 2 --mock-workers 4 --loadgen-workers 2

python3 -B -m unittest discover -s scripts -p 'test_benchmark*.py' -v
python3 -B -m unittest discover -s scripts -p 'test_perf_gateway.py' -v
go test scripts/gateway_bench.go scripts/gateway_bench_test.go
```

`--offline` 仅适用于已经缓存的依赖。压测资源采样当前仅在 Darwin 启用；换 Linux 不能拿缺失 CPU/RSS 当作零成本。未运行全工作区 Rust 测试、严格 Clippy 或对手全部测试套件；本次验证是双方 release 构建、共同 fixture、38 项 Python 压测/HTTP framing 回归、Go fixture 测试、120 次主矩阵完整语义校验（另有 60 次独立复测、45 次 passthrough 对照）、全部 225 份捕获响应/上游请求的离线重解析、6 个错误数据审计拒绝测试和所有正式请求的轻量校验。历史仓库报告不是这次的测试结果。
