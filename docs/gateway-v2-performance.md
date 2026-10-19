# 网关三项能力：性能与可复现验收

日期：2026-10-17。本报告对应 [路由、观测与统一计量](gateway-v2.md) 的实现，不覆盖此前 HTTPS/自适应池的独立性能结论。

## 1. 结论先行

- 三项功能已实现于共享引擎；默认保持固定上游、关闭观测。候选选择、共享 quota 准入、借用计量证明、融合改写、观测记账/有界入队的暖机零分配断言通过；**不是整个 HTTP/TLS/插件请求零分配**。
- 小包正式 A/B：默认新版相对冻结旧版的吞吐中位数变化为 **−1.78%～+0.99%**。路由 + 指标 + W3C trace 的吞吐变化为 **−5.75%～+1.89%**，网关 CPU/请求增加 **2.22%～5.99%**。不能把启用功能称为零成本。
- 每请求 20,000 文本事件的 SSE 测试全部保持内容顺序、usage、终止标志和单次上游调用。原始流开启可选 usage 分析后，网关 CPU/请求 **1.982 → 2.983 ms（+50.48%）**；这一开关默认关闭，严格计费/TPM 的可信计量不由该开关决定。
- 首轮长 SSE 转换默认新版 p99 比旧版高 **24.93%**；独立 5 轮复测没有重复出现（**10.523 vs 10.765 ms**）。两组原始数据均保留，不能据此承诺任意主机/负载下绝不退化。
- 正式、burst、独立复测合计 **165 条测量、105 次完整语义校验、5,213,359 次成功请求、0 错误**。这些是本地 mock、短时间 closed-loop 样本，不是生产 SLO 或长期稳定性认证。

## 2. 测量方法与实际覆盖

本机 Apple M1 Pro、8 个逻辑 CPU，macOS `27.0.1` arm64；rustc `1.95.0 (59807616e 2026-04-14)`、Cargo 1.95.0、Go 1.24.4、Python 3.13.1。release 使用仓库的 thin LTO、单 codegen unit、strip 配置。

| 档位 | 实际配置 |
| --- | --- |
| `direct` | 客户端直接访问本地 OpenAI mock，作为设备/负载生成器参照；转换场景也仍是 OpenAI，不冒充协议转换对照 |
| `restai_before` | 改动前单独冻结的 release 可执行文件，固定上游、观测关闭 |
| `restai` | 新 release，固定上游、观测关闭；与 before 相同配置 |
| `restai_features` | 新 release，单 deployment 模型路由 + deployment 并发准入 + 固定维度 metrics + 新 W3C trace；usage=false |
| `restai_observed` | 与 features 相同，额外 usage=true |

后三档使用同一新二进制，仅切换配置。此 A/B **不含 tenant 鉴权/预付费 journal、账户 RPM/TPM、多个候选故障扫描、JSONL exporter 或 scrape 请求**；这些有独立正确性/容量回归或组件基准，不将单 deployment 的结果外推到全部组合。原生/JS 用户扩展的任意执行成本亦不在这些 HTTP 表内。

- loopback HTTP/1.1 keepalive；网关 2 workers，mock 与 loadgen 各 `GOMAXPROCS=2`；无 TLS、无真实供应商、无外网下载、无真实模型计费。
- JSON 请求为 256 字节 content，响应为固定短文本；小 SSE 为 32 个文本事件。`raw` 是 OpenAI→OpenAI，`convert` 是 OpenAI 客户端→Anthropic 上游→OpenAI 响应。
- 正式套件并发 1/32，3 轮，每档先 0.5 秒暖机再测 2 秒；轮次间轮转/反转执行顺序。没有与编译/其他压测并行，但未锁频、未做 CPU 绑核，宿主其他进程与温度仍可能影响结果。
- burst 套件每请求 20,000 个文本事件，3 轮×2 秒、并发 1；mock 预生成并尽快写出，不以真实模型 token 间隔发送。它是**大流/高频 SSE 测试，不是长时间 soak**。
- 独立复测只测 burst 转换、direct/before/default，5 轮×4 秒，并发 1。没有删除/覆盖首轮数据，也没有拿复测替换不利的首轮 p99。
- 每档每轮先完整解析响应，校验文本/顺序、usage、finish、`[DONE]`，并 capture 上游协议/path/model/stream/请求内容；负载期间每请求检查状态/正文标记/文本片段数量，另外对 mock 计数核对一请求一次上游、流模式不变。负载检查不是每请求完整 JSON/SSE 语义证明。
- RPS 包含生成器的检查与完成 drain；单请求 latency 从创建请求到读完 body，**不含读完后的正文有效性检查**。因此长流的 RPS 倒数不等于 latency，生成器/内存扫描也可能是瓶颈，不能当作网关的极限吞吐。TTFT 字段只是固定 fixture 文本字节探针，不是通用语义 TTFT，也不是模型推理时间。
- CPU 是 macOS `proc_pid_rusage` 的进程 user+system 时间差/成功请求，按 Mach timebase 换算；不含 mock/loadgen CPU。RSS 为每 50ms 采样的进程 RSS 最大值，表中再取各轮中位数；不是分配字节数、精确瞬时峰值或内存硬上限。
- 表中 p99 是各轮 p99 的中位数，**不是合并所有请求后的 p99**；完整每轮与 min–max 均保存在 JSON。closed-loop 结果不排除 coordinated omission，不用于开放流量的排队尾延迟承诺。

## 3. 默认路径 before/after

RPS 以“中位数 [最小–最大]”表示；p99 单位 ms。下表全部 8 个场景均保留，不挑最好的一轮。

| 场景 | 并发 | 旧 RPS | 新 RPS | Δ RPS | 旧→新 p99 |
| --- | ---: | ---: | ---: | ---: | ---: |
| JSON 直通 | 1 | 6,987 [6,893–7,035] | 6,863 [6,857–6,980] | -1.78% | 0.220→0.227 |
| JSON 直通 | 32 | 33,170 [32,466–33,450] | 33,498 [32,460–33,560] | +0.99% | 1.735→1.711 |
| JSON 转换 | 1 | 6,768 [6,745–6,855] | 6,769 [6,744–6,792] | +0.01% | 0.219→0.221 |
| JSON 转换 | 32 | 33,270 [31,302–33,923] | 33,372 [32,986–33,486] | +0.31% | 1.719→1.661 |
| SSE 直通 | 1 | 6,001 [5,910–6,046] | 5,993 [5,953–6,056] | -0.14% | 0.220→0.225 |
| SSE 直通 | 32 | 30,651 [30,242–30,807] | 30,870 [26,364–30,920] | +0.71% | 1.801→1.751 |
| SSE 转换 | 1 | 5,228 [5,158–5,245] | 5,210 [5,121–5,237] | -0.34% | 0.262→0.246 |
| SSE 转换 | 32 | 27,070 [26,270–27,688] | 27,261 [27,122–27,754] | +0.71% | 2.206→2.133 |

默认路径 CPU/请求中位数相对旧版变化 −0.44%～+2.34%；各场景新版 RSS 轮中位数比旧版增加约 0.03～0.56 MiB。没有用原始 RSS 短测声称“没有泄漏”或“所有资源零增长”。例如 JSON 直通并发 1 的新版吞吐为 −1.78%、p99 为 +3.05%，如实保留，不写成严格不退化。

## 4. 按需启用功能的代价

下表为并发 32，各项为 3 轮中位数；全部并发 1 结果和各字段 min–max 见 summary JSON。CPU 单位为 ms/请求，RSS 单位 MiB。

| 场景 | 档位 | RPS | p99 ms | CPU ms/请求 | RSS MiB |
| --- | --- | ---: | ---: | ---: | ---: |
| JSON 直通 | `restai` | 33,498 | 1.711 | 0.05374 | 10.80 |
| JSON 直通 | `restai_features` | 32,727 | 1.756 | 0.05633 | 10.83 |
| JSON 直通 | `restai_observed` | 32,009 | 1.770 | 0.05570 | 10.77 |
| JSON 转换 | `restai` | 33,372 | 1.661 | 0.05662 | 10.62 |
| JSON 转换 | `restai_features` | 31,623 | 1.831 | 0.05936 | 10.58 |
| JSON 转换 | `restai_observed` | 32,193 | 1.792 | 0.05924 | 10.70 |
| SSE 直通 | `restai` | 30,870 | 1.751 | 0.05638 | 10.81 |
| SSE 直通 | `restai_features` | 30,588 | 1.810 | 0.05914 | 10.84 |
| SSE 直通 | `restai_observed` | 30,208 | 1.869 | 0.06190 | 10.95 |
| SSE 转换 | `restai` | 27,261 | 2.133 | 0.07172 | 10.86 |
| SSE 转换 | `restai_features` | 25,695 | 2.517 | 0.07532 | 11.05 |
| SSE 转换 | `restai_observed` | 26,267 | 2.059 | 0.07490 | 11.14 |

例如小 SSE 转换启用 features 后，RPS −5.75%、p99 +18.03%、CPU/请求 +5.02%。usage=true 某些轮次的 RPS/p99 看起来反而更好，并不能解释为解析 usage 会加速；这表明短样本与系统调度噪声不可忽略。JSON 直通 + usage 的一轮并发 32 RPS 只有 23,819，另外两轮约 32,009/33,036，原样保留。

## 5. 20,000 事件 SSE 与独立复测

下面为首轮 3 轮套件，RPS 同样含区间；其余为轮中位数。

| 场景 | 档位 | RPS [min–max] | p99 ms | CPU ms/请求 | RSS MiB |
| --- | --- | ---: | ---: | ---: | ---: |
| 原始大 SSE | `restai_before` | 105.98 [105.20–106.78] | 5.083 | 1.950 | 8.84 |
| 原始大 SSE | `restai` | 106.49 [105.58–106.86] | 4.907 | 1.941 | 9.66 |
| 原始大 SSE | `restai_features` | 105.70 [103.19–106.53] | 5.023 | 1.982 | 9.62 |
| 原始大 SSE | `restai_observed` | 108.11 [103.63–111.54] | 4.308 | 2.983 | 9.86 |
| 转换大 SSE | `restai_before` | 66.47 [66.39–66.95] | 10.401 | 9.601 | 9.08 |
| 转换大 SSE | `restai` | 65.64 [63.57–66.68] | 12.994 | 9.609 | 9.64 |
| 转换大 SSE | `restai_features` | 66.41 [66.36–66.72] | 10.330 | 9.626 | 9.81 |
| 转换大 SSE | `restai_observed` | 64.76 [64.67–65.06] | 10.691 | 9.987 | 9.75 |

原始大 SSE 的 usage 分析需要扫描事件；CPU 增加约 1 ms/请求是实测成本。不能因为该档 RPS 在这组短测中更高就声称分析“免费”或更快。

首轮默认转换 p99 的 3 轮值为 **10.169 / 15.394 / 12.994 ms**，旧版为 **10.401 / 10.149 / 10.579 ms**。这是不可省略的回退样本。独立复测结果如下：

| 档位 | RPS [min–max] | p99 ms [min–max] | CPU ms/请求 |
| --- | ---: | ---: | ---: |
| `restai_before` | 66.292 [64.388–66.483] | 10.765 [10.479–14.560] | 9.6220 |
| `restai` | 66.229 [66.158–66.297] | 10.523 [10.422–10.895] | 9.6372 |

复测默认路径相对旧版 RPS −0.095%、p99 −2.25%、CPU/请求 +0.158%。结合两组样本，只能说**未复现持续的转换 CPU/吞吐退化，首次尾延迟差异不稳定**；没有 profile、锁频或长期样本来严格归因，不宣称已证明系统噪声是唯一原因。

## 6. 组件基准与性能不变量

下列 release 微基准实际执行，测量对象不是完整 HTTP 请求：

| 组件 | p50 | p99 | 样本 |
| --- | ---: | ---: | ---: |
| 模型候选选择 + 许可释放 | 167 ns | 250 ns | 100,000 |
| 观测对象创建/完成/指标记账，无 trace 随机数或 exporter | 125 ns | 125 ns | 100,000 |
| 鉴权 + 两层 GCRA + 并发 | 292 ns | 375 ns | 100,000 |
| 预付费鉴权/扫描/预留/提交 | 1,167 ns | 2,458 ns | 20,000 |

预付费 admission 含 persistence backpressure 的单机组件吞吐为 67,380 accepted/s；这不是推理请求 RPS。时钟粒度、调频及先前编译后温度都会影响纳秒数，没有据此设置不稳定的 CI 墙钟门槛。

持续回归的重点：prepare 阶段解析配置与句柄；暖机候选/共享 quota 选择、借用文本/工具证明、融合 model/stream/usage 改写、观测记账及有界队列入队零分配；SSE token 循环不新增共享额度扣减、export IO、全局锁或逐 token 时钟；许可/资金/未知用量在取消、错误、跨线程与 reload 下守恒。这些不变量不等于加密随机 trace ID、完整解析或用户扩展没有成本。

## 7. 复现与证据

原始 JSON 的二进制哈希与当前冻结文件再次核对一致：

| 对象 | SHA-256 |
| --- | --- |
| before 可执行文件 | `5d07c796a9a82d4d92d198a6b802b0f038227b151296006623accf11ca9d2608` |
| after 可执行文件 | `8d8c8393aff79399bb7d75d627e4554b3fa89e3903847bfc05ed0a41a15f28d3` |
| Go mock/loadgen 可执行文件 | `529ca25f032a4d33ffda4094351ff2a0978697d0a0cfd739bf7bee4386a03b11` |

before 不是同一个 after 文件换名。平台二进制留在本机忽略的 `target/gateway-v2-before/restai` 与 `target/gateway-v2-verified/release/restai`；可移植交付用独立源码快照与 source manifest，不要求其他机器生成相同 Mach-O 哈希。

证据文件位于 `docs/benchmarks/`：

- `gateway-v2-http-2026-10-17.json`：120 条正式测量/60 次语义校验。
- `gateway-v2-burst-2026-10-17.json`：30 条大 SSE 测量/30 次校验。
- `gateway-v2-burst-confirmation-2026-10-17.json`：15 条独立复测/15 次校验。
- `gateway-v2-summary-2026-10-17.json`：从所有原始记录重算的每组中位数/min/max、全部档位与差值，不只保存报告中摘取的表。
- `gateway-v2-provenance-2026-10-17.json`：工具链、源码文件 manifest、依赖解析差异与证据文件哈希。
- `gateway-v2-before-source-2026-10-17.tar.gz` / `gateway-v2-after-source-2026-10-17.tar.gz`：独立 before/after 源码，排除 target、真实凭据、运行数据与递归 benchmark 档案；旧文档引用的历史大档案不随源码打包。
- `gateway-v2-wire-2026-10-17.tar.gz`：三套测试的生成配置、进程日志和完整语义响应/上游 capture，仅合成 mock 数据。
- `gateway-v2-validation-2026-10-17.json` / 同名 `.tar.gz`：真实执行的验证命令/结果及成功日志。早期未完成预热/陈旧 target 缓存失败不混入成功证据。

在仓库根目录复现（需要相应 Rust/Go 工具链；`--offline` 要求已缓存依赖）：

```sh
mkdir -p target/gateway-v2-repro-before
# 解压到独立目录，避免覆盖当前源码。
tar -xzf docs/benchmarks/gateway-v2-before-source-2026-10-17.tar.gz \
  -C target/gateway-v2-repro-before
cargo build --offline --locked --release --bins \
  --manifest-path target/gateway-v2-repro-before/Cargo.toml \
  --target-dir target/gateway-v2-repro-before-build
cargo build --offline --locked --release --bins --target-dir target/gateway-v2-repro-after-build
go build -o target/gateway-v2-repro-bench scripts/gateway_bench.go
python3 -B scripts/benchmark_gateways.py \
  --bench target/gateway-v2-repro-bench \
  --baseline target/gateway-v2-repro-before-build/release/restai \
  --restai target/gateway-v2-repro-after-build/release/restai \
  --restai-features target/gateway-v2-repro-after-build/release/restai \
  --restai-observed target/gateway-v2-repro-after-build/release/restai \
  --output target/gateway-v2-reproduced.json \
  --cases json_small_raw,json_small_convert,sse_small_raw,sse_small_convert \
  --concurrency 1,32 --rounds 3 --duration 2 --workers 2
```

burst 使用同一命令更改 `--output` 为新路径、`--cases sse_burst_raw,sse_burst_convert --concurrency 1 --burst-duration 2`；复测去掉 features/observed，只保留 `--cases sse_burst_convert --rounds 5 --duration 4 --burst-duration 4`。每次输出必须使用新文件名，脚本拒绝复用已有 artifacts 目录。Windows 可执行文件名加 `.exe`；本报告的进程 CPU/RSS 实现在 macOS，不能当作其他系统已测。

整个证据包可在仓库根目录校验：

```sh
shasum -a 256 -c docs/benchmarks/gateway-v2-2026-10-17.sha256
```

重新计算原始数据汇总（不依赖输出文件里的现成 summary）：

```sh
python3 -B - <<'PY'
import json, statistics
from collections import defaultdict
from pathlib import Path
for path in sorted(Path('docs/benchmarks').glob('gateway-v2-*-2026-10-17.json')):
    data = json.loads(path.read_text())
    if 'records' not in data:
        continue
    assert data['metadata']['completed']
    assert all(x['result'] == 'pass' for x in data['semantic_checks'])
    groups = defaultdict(list)
    for row in data['records']:
        assert row['errors'] == 0 and row['one_upstream_per_request']
        assert row['upstream_same_stream_mode']
        groups[row['case'], row['concurrency'], row['kind']].append(row)
    for key, rows in sorted(groups.items()):
        fields = {}
        for field in ('rps', 'latency_p99_ms', 'gateway_cpu_ms_per_request', 'rss_peak_mib'):
            values = [r[field] for r in rows if field in r]
            if values:
                fields[field] = (statistics.median(values), min(values), max(values))
        print(path.name, key, fields)
PY
```

## 8. 尚未覆盖的性能承诺

本次没有新功能下的真实 TLS/H2 A/B、Linux/Windows 真机、生产模型网络、开放流量/多租户争用、全部 4,096 deployments/65,536 规则规模或长时间 RSS soak；无 MSRV 1.88 实测。不能把此前其他版本的 HTTPS 报告移作本次全部开关组合的验收。跨节点额度/资金中心、完整 Responses/多模态转换、OTLP 网络客户端也未在本次交付。

对于“极端性能、极致扩展”，本次落实的是可裁剪功能、编译式计划、有界资源/热路径与扩展契约，并提供实际基线和成本；**没有承诺任意代码插件、供应商、硬件、负载下绝对最快或完全无开销**。
