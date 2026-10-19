# HTTPS 上游 benchmark 与有界并发优化

测试日期：2026-10-17（Asia/Shanghai）。正式矩阵开始：2026-10-17T14:53:15.624459+08:00。报告生成：2026-10-17T15:07:45.969627+08:00。

## 结论先行

**有效收益集中在 HTTP/2 并发流名额受限、上游处理/输出时间较长的场景；不是所有 HTTPS 请求都更快。** 默认仍为每 worker 一个池。显式 4 池的本机实测：

- peer 每连接 32 流、20 ms 模拟处理的 JSON：吞吐 **3.34×**（2,765.7 → 9,248.1 RPS），p99 160.70 → 43.16 ms。
- 定速跨协议 SSE，C256：吞吐 **3.78×**；C1024：**4.56×**。这是减少连接内排队、增加上游允许的物理连接名额，不是模型更快或密码学计算凭空减少。
- 32 秒/请求的 1024 并发完整波次：全部完成时间 160.51 → 64.31 s，缩短 59.9%。**该项只有 1 波，不伪装成 3 轮中位数。**
- 高频短 H2 SSE 基线有稳态错误，不计算性能胜负；最终 4 池优化版在所有正式样本中计量/预热均为零错误。默认单池在极高频小帧 C256 诊断中仍有错误，**不能宣称根治任意 H2 小帧突发**。
- 普通即时 H2 JSON 的 4 池结果有退化，H1 也没有稳定显著加速，因此 **不能全局默认开启 4 池**。连接数、冷启动、RSS 与服务器配额均有代价，详见完整表格。

本轮只比较 restai 自身优化前后，未重新测 agentgateway/TensorZero/Helicone 的 HTTPS，不继承历史明文 HTTP 的跨项目排名。

## 1. 先冻结基线，再优化

1. 原始代码只增加额外 PEM CA 信任能力，构成 HTTPS 基线；未关闭证书或主机名验证。
2. 最终比较前，把基线 Cargo manifest/lock 对齐到优化版的 `tower 0.5.3` `limit` feature。没有升级任何依赖版本，避免把依赖差异算作源码优化。支持补丁为 `docs/benchmarks/https-baseline-support-2026-10-17.patch`。
3. 冻结基线与优化版 Release 二进制，分别记录 SHA256、源码逐文件摘要、编译器版本。构建过程中发现共享 target 的顶层输出被另一工作空间覆盖，能力探针拦住了误测；最终优化产物在清理本项目生成的 release 包后重新编译。**复现须使用两个独立 target 目录。**
4. 最终三组运行的二进制、Go fixture、Python harness、CA 摘要均完全相同。只改变优化版显式分片数（正式 4、默认对照 1），没有在两版之间换负载。
5. 基线→优化补丁：`docs/benchmarks/https-optimization-2026-10-17.patch`。两份补丁已在初始源码副本重放，并逐字节验证 Cargo + src 等于最终源码；源码未提交到 Git，不编造 commit ID。

| 产物 | SHA256 |
|---|---|
| CA 支持、依赖对齐后的基线 | `51ebf9bb8be2f7834db55b8293dac8067468cd3ca36071dd06b5fe2fcc16e6a8` |
| 最终优化版 | `721757656c9724251f47fec84803e3053fb52ca9b67e8d7fa9879f69c586b8de` |
| Go mock/load generator | `c7557712f9aac3bbad981e7694effa7351af6a6c7206f57c4cd8e4a1955e4cc0` |

完整来源见 `docs/benchmarks/https-provenance-2026-10-17.json`。

## 2. 测试设计与准确边界

- Apple M1 Pro，8 核，32 GiB；macOS-27.0.1-arm64-arm-64bit-Mach-O。`rustc 1.95.0 (59807616e 2026-04-14)`；`go version go1.27.1 darwin/arm64`。
- 默认 Release、thin LTO、codegen-units=1；三协议与 JavaScript feature 编入，但负载无 JS/filter/billing 插件。两版日志均关闭。
- gateway 2 worker，mock 和 load generator 各 `GOMAXPROCS=2`；无 CPU 绑核或系统级 CPU 限额。均在同机 loopback；**下游 HTTP/1.1，上游真实 TLS + ALPN H1/H2**，不是下游 HTTPS 压测。
- mock 生成独立自签 CA 与含 localhost/127.0.0.1 SAN 的服务证书，私钥只放在 ignored `target/`、0600，不修改系统 trust。两版必须拒绝不信任 CA、错误 hostname，且上游 POST 数为零。
- H1/H2 由服务端强制；检查实际请求协议、TLS1.3、stream 模式与请求计数。H2 peer 限额保持 32/128/256（按场景），验证单连接全程峰值不超过 peer。没有调大保护预算或禁用校验。
- 正式 13 类 × 3 轮 × before/after；冷波次无预热，其余持续负载窗口 4 s，同一个 load-client 先预热 1 s、drain，然后以 stdin barrier 开始 CPU/请求计数。每样本重启 gateway/mock、独立 HOME；A/B 顺序按轮和场景交替。汇总中位数，附 min–max，不选最好一轮。
- 预热错误单列，**不抛弃、不重跑挑成功样本、不由网关重试 POST**。稳态有错误的场景完整保留，但不参与性能排名。`--record-failures` 允许继续完成矩阵，不意味着错误通过校验。
- 闭环固定并发：4 s 停止发起新请求后等待在途完成，RPS 分母包含 drain 时间。高排队样本真实 elapsed 可能明显大于 4 s。这是完成吞吐，不是开放环路到达率/饱和生产容量，也不估计协调遗漏修正后的 SLA。
- SSE 验证 hello 文本数、20,000 个编号 delta 顺序、role/finish/usage/DONE；校验一份完整计量响应和实际上游语义，计量循环逐响应检查状态/完整文本/终止/错误标记。完整解析在计时后，不删除合法输出换取速度。
- 定速流 32 个文本 delta、每个 10 ms；长流每个 1000 ms（约 32 s）。20 ms 是 **mock 处理延迟，不是注入的网络 RTT**。没有真实公网、丢包、带宽或运营商连接配额模拟。
- `max_inflight/max_reading/max_connections=4096`、路由/origin=4096、编码 body 预算 1 GiB，两版一致；子进程 FD soft limit 8192，不修改系统参数。这些不是生产默认容量。
- RSS 每 50 ms 采样，并非硬峰值/上限；很短的冷波次可能漏采真实峰值。CPU 是 gateway 进程 CPU/成功请求，不是整机 CPU；更多完成请求会增加总 CPU，即使每请求 CPU 降低。
- “handshakes”计数定义为成功 TLS 且至少携带一次 POST 的连接，非全部尝试。暖池通常无新握手，不能用其 resumed fraction=0 推断 TLS resumption 无效；JSON 中保留 accepted/handshakes/resumed 三种计数。

## 3. 稳态吞吐、尾延迟与 RSS（正式 3 轮中位数）

下表仅列两版 3 轮稳态均零错误、请求计数正确的场景；预热错误仍见第 5 节。RPS 增长率为“后/前 − 1”，不把 3.9× 写成 +390%。

| 场景 | 前 RPS | 后 RPS | 吞吐变化 | 前/后 p99 ms | 前/后 RSS MiB |
|---|---:|---:|---:|---:|---:|
| H1 JSON / C32 | 34,348.0 | 34,689.7 | +1.0% | 1.63 / 1.56 | 11.4 / 12.2 |
| H1 JSON / C256 | 35,654.3 | 35,206.1 | -1.3% | 9.37 / 11.96 | 36.2 / 47.3 |
| H2 JSON / C32 | 28,383.4 | 25,978.8 | -8.5% | 1.74 / 1.88 | 10.4 / 11.2 |
| H2 JSON / C256 | 37,176.4 | 33,487.1 | -9.9% | 9.39 / 11.44 | 26.0 / 24.3 |
| H2 JSON / C1024 | 43,631.0 | 28,061.7 | -35.7% | 32.13 / 42.54 | 67.7 / 64.2 |
| H2 JSON / C256 / peer32 / 20ms | 2,765.7 | 9,248.1 | +234.4% | 160.70 / 43.16 | 22.8 / 24.4 |
| H1 定速 SSE 直通 / C256 | 720.9 | 727.0 | +0.8% | 369.16 / 367.57 | 31.9 / 31.3 |
| H2 定速 SSE 转换 / C256 / peer32 | 136.1 | 515.0 | +278.3% | 2757.69 / 760.63 | 19.1 / 21.2 |
| H2 定速 SSE 转换 / C1024 / peer32 | 133.6 | 609.3 | +356.0% | 8631.92 / 1967.35 | 49.2 / 50.6 |
| H2 20,000 delta burst 转换 / C1 | 65.7 | 65.6 | -0.1% | 11.31 / 11.48 | 10.3 / 11.0 |

**退化不是隐藏项。** 即时短 JSON 没有长时间占用流名额；根据连接数与 CPU/请求数据，额外连接带来的调度/TLS record/池维护开销是合理解释，但本轮没有逐函数 CPU profile，不能精确归因各项比例。按当前实测，4 池不应在这类负载开启。H1 高并发 JSON 的多池还明显增加空闲物理连接/RSS；此处的 `shards` 是请求池分片，不是准确控制每 host 的连接上限。

### 轮间范围与资源成本

| 场景 | 前 RPS min–max | 后 RPS min–max | 前/后 CPU ms/成功请求 | 前/后存活连接 |
|---|---:|---:|---:|---:|
| H1 JSON / C32 | 33,839.7–34,988.8 | 34,544.1–34,800.7 | 0.053 / 0.054 | 34 / 44 |
| H1 JSON / C256 | 35,428.7–35,657.5 | 34,932.6–35,616.3 | 0.053 / 0.054 | 291 / 618 |
| H2 JSON / C32 | 28,330.2–29,459.2 | 25,668.6–26,050.7 | 0.060 / 0.068 | 2 / 8 |
| H2 JSON / C256 | 34,719.6–39,669.8 | 26,791.9–33,794.2 | 0.050 / 0.054 | 2 / 8 |
| H2 JSON / C1024 | 43,588.0–44,158.3 | 27,291.7–37,427.7 | 0.044 / 0.065 | 2 / 8 |
| H2 JSON / C256 / peer32 / 20ms | 2,705.3–2,781.2 | 7,900.3–10,655.7 | 0.078 / 0.060 | 2 / 8 |
| H1 定速 SSE 直通 / C256 | 707.4–730.1 | 718.2–727.3 | 0.737 / 0.673 | 256 / 264 |
| H2 定速 SSE 转换 / C256 / peer32 | 119.5–136.5 | 498.1–543.0 | 1.177 / 0.666 | 2 / 8 |
| H2 定速 SSE 转换 / C1024 / peer32 | 126.2–134.1 | 605.2–617.7 | 1.175 / 0.662 | 2 / 8 |
| H2 20,000 delta burst 转换 / C1 | 65.5–65.9 | 64.2–66.0 | 10.515 / 10.500 | 1 / 5 |

CPU 为各轮每请求值的中位数，存活连接为计量结束值。H2 的 2→8 是实测，不是只从配置推断。可增加连接数，不等于可突破供应商每账号限额。

### SSE 文本首包（TTFT）

| 场景 | 前/后文本 TTFT p50 ms | 前/后文本 TTFT p99 ms |
|---|---:|---:|
| H1 定速 SSE 直通 / C256 | 13.97 / 13.28 | 20.12 / 19.70 |
| H2 定速 SSE 转换 / C256 / peer32 | 779.40 / 19.55 | 2367.63 / 394.99 |
| H2 定速 SSE 转换 / C1024 / peer32 | 3452.24 / 1184.97 | 8247.67 / 1584.82 |
| H2 20,000 delta burst 转换 / C1 | 0.54 / 0.52 | 0.79 / 0.83 |

TTFT 从请求发起到收到包含首段 hello 文本的 body 字节，包含连接/排队；不把只有 role、心跳或响应头当首 token。大幅降低长流 TTFT 主要是缩短等待 H2 名额的时间，不是 token 生成算法更快。

## 4. 冷启动与 1024 长流波次

H1 冷场景为全新 gateway 的 **32 请求单波**，服务端每响应关连接、无预热。三轮全部完成 elapsed 中位数：13.05 → 12.28 ms。波次很短且受调度影响，不能把 `32/elapsed` 宣称为持续 TLS 建连吞吐；本轮没有完成持续 H1 churn/resumption 容量测试。

长波次为全新 gateway、1024 个客户端同时各发一次 32 秒定速 SSE，peer128；包含完整建连/排队/输出，未预热：

| 指标（仅 1 个完整波次） | 优化前 | 优化后 4 池 |
|---|---:|---:|
| 1024 请求全部完成时间 | 160.51 s | 64.31 s |
| 请求完成 p99 | 128,458.92 ms | 64,283.26 ms |
| 首文本 p99 | 97,374.04 ms | 33,182.47 ms |
| 采样 RSS | 46.53 MiB | 56.06 MiB |
| 上游全程峰值活跃请求 | 256.00  | 977.00  |
| 上游单连接峰值活跃请求 | 128.00  | 128.00  |
| 计量结束存活连接 | 2.00  | 8.00  |
| 错误数 | 0.00  | 0.00  |

实际 worker 分配和每连接活跃数决定是否溢出到下一波，不能仅按“配置了 4 分片”推导必定 4×。这项只有 1 样本，主要验证长连接容量，不声称统计显著的生产 p99。

## 5. 错误与不排名项（没有删掉失败请求）

| 场景 | 前/后计量失败数（3轮合计） | 前/后计量失败率 | 前/后预热失败数 | 状态 |
|---|---:|---:|---:|---|
| H1 定速 SSE 直通 / C256 | 0 / 0 | 0.0000% / 0.0000% | 35 / 0 | 稳态可比；预热错误单列 |
| H2 高频短 SSE 转换 / C32 | 598 / 0 | 0.1945% / 0.0000% | 92 / 0 | **不做性能排名** |
| H2 高频短 SSE 转换 / C256 | 2,089 / 0 | 0.6341% / 0.0000% | 481 / 0 | **不做性能排名** |

跨正式矩阵、长波次与默认对照合计：

| 版本 | 计量成功 | 计量失败 | 预热成功 | 预热失败 |
|---|---:|---:|---:|---:|
| before | 3,634,255 | 2,687 | 881,725 | 608 |
| after（包括 4 池与默认对照） | 3,424,097 | 0 | 831,805 | 0 |

1. 初期 H1 新连接突发复现 `ConnectionReset`（TCP connect，OS 54），不是证书关闭/改成 HTTP 后“解决”。加入共享 connector 限额后 8 轮独立启动约 24 万请求无错误；最终数据另按实际样本报告，不能证明以后永不失败。
2. 高频短 H2 转换基线有大量提前 reset/GOAWAY；已知旧诊断明确包含 `too_many_data_frames`。应用层协议完成后立即丢弃 HTTP body，会留下未消费尾帧并制造多余 CANCEL。最终增加有界尾帧消费，4 池样本零错误；不能用基线成功子集 RPS 和优化版做公平性能排名。
3. **仍有边界**：优化版默认单池、C256 高频短 SSE 的独立诊断有 56 次稳态错误（C32 为零），同一最终二进制 SHA；小帧突发在单连接上的依赖保护预算尚未彻底解决。本次没有修改 h2/Hyper 安全阈值、没有关闭保护、没有偷偷重试计费请求。高并发短流应优先限制每 origin 并发、确认上游允许后分片，并另做持续压力验证；不能宣称默认任意负载已零错误。
4. 初版 fixture 在每个终止元数据后 flush，H2 会附加空 END_STREAM DATA；为了对比正常流式路径，在冻结正式规则前统一改为“每个文本 delta 即时 flush、终止元数据随最后一个非空 frame 结束”，没有额外等待未来 token。**两版完全相同**，原失败保存在诊断；这不证明所有碎片化/空尾帧上游安全。即便校准后，短 H2 SSE 的基线失败仍完整列出，没有继续改负载让它过。
5. 早期两次暖机失败、formal-v3 基线暖机失败、formal-v4 短 H2 稳态失败均保留在 ignored 本地 `target/https-bench/`；不与最终批次混算。精简可提交诊断见 `docs/benchmarks/https-diagnostics-2026-10-17.json`。

## 6. 实际落地的优化

- `src/gateway_runtime/src/gateway/engine/transport.rs`：每 worker 1..=16 个**独立** reqwest Client，不是 clone 共用同一池；仅 HTTPS 轮询，HTTP 仍选第一个池。默认 1 无新轮询原子；显式 4 的请求准入、路由/origin 配额不变。
- 每 worker/同一代 transport 的所有分片和 origin 共享 `upstream_max_connecting`（默认 16，1..=256）。Tower layer 只包裹实际 DNS/TCP/TLS connector，活跃响应/SSE 不持有建连名额；取消释放。等待受外层 `upstream_header_timeout_secs` 限制，拿到名额后的建立另受 `connect_timeout_secs` 限制。它不是跨进程总连接上限；多 worker/不兼容代际会叠加。
- `gateway/engine/upstream.rs`：H2 协议完成后先消费至多 8 个**已就绪**尾帧、不等待；剩余复用实例有界 drain，默认最多 32 任务、200 ms/64 KiB、后台另限 1024 帧，满即丢弃/reset，不创建无界任务。下游取消/流错误不启动回收，不延后已输出的 DONE。
- CA 在准备/重载时读取、比较**内容**（支持同路径轮换），不在请求热路径读文件。连接超时、CA 内容、分片数、建连上限兼容时跨 reload 保留全部池/游标；不兼容时新池替换，旧 SSE 保留旧池。
- 仍保留证书/hostname 校验、peer SETTINGS、H2 保护、TCP_NODELAY、90 s idle、禁重定向/环境代理、原有计费 POST 不盲目重试策略。

之前的长 SSE 转码/64 KiB 已就绪事件合并已包含在**两版**基线中，不重复记为这次收益；这次主要优化 HTTPS/H2 连接容量与生命周期，而非重新声称跨协议编码算法获得数倍 CPU 加速。

## 7. 默认行为对照（不显式启用 4 池）

同一最终二进制、相同负载，`--after-shards 1`，每项 3 轮：

| 默认单池对照 | 前 RPS | 新版默认 RPS | 变化 | 前/后稳态错误 |
|---|---:|---:|---:|---:|
| H2 JSON / C32 | 28,878.8 | 28,002.3 | -3.0% | 0 / 0 |
| H2 JSON / C256 | 35,717.1 | 34,864.6 | -2.4% | 0 / 0 |
| H2 定速 SSE 转换 / C256 / peer32 | 146.0 | 136.8 | -6.3% | 0 / 0 |

此表用于区分默认路径与 opt-in 容量收益，不代表覆盖所有默认负载；特别是第 5 节的高频短 H2 C256 保护触发仍是未完成项。不要把几百分点短样本波动宣称为稳定优化。

配置建议（仅在确认 H2 流名额受限、且上游允许多连接后）：

```toml
# 可选；公共 CA 上游无需配置私有根
# upstream_ca_file = "certs/upstream-ca.pem"
upstream_pool_shards = 4
upstream_max_connecting = 16
```

普通 H1、低并发和 CPU/带宽瓶颈保留 `upstream_pool_shards = 1`。建连限额按服务器/部署实测调整，不能保证 16 在所有环境最优。

## 8. 复现与验证

从当前源码还原基线，**分别使用 target 目录，禁止共用最终输出**（以下命令在仓库根目录执行；无外部模型请求）：

```sh
mkdir -p target/https-repro/before
rsync -a src Cargo.toml Cargo.lock target/https-repro/before/
patch -R -p1 -d target/https-repro/before < docs/benchmarks/https-optimization-2026-10-17.patch
cargo build --offline --locked --release --bins \
  --manifest-path target/https-repro/before/Cargo.toml --target-dir target/https-repro/build-before
cargo build --offline --locked --release --bins --target-dir target/https-repro/build-after
GOTOOLCHAIN=local GOPROXY=off GOSUMDB=off go build -o target/https-repro/bench scripts/https_bench.go
target/https-repro/bench -mode=cert -cert-dir=target/https-repro/certs
# Go 1.26+；本次实际为 Go 1.27.1
CASES=$(python3 -c "import sys;sys.path.insert(0,'scripts');import benchmark_https as b;print(','.join(s.name for s in b.SCENARIOS if s.name!='h2_long_wave_1024'))")
python3 scripts/benchmark_https.py --bench target/https-repro/bench \
  --baseline target/https-repro/build-before/release/restai \
  --after target/https-repro/build-after/release/restai --after-shards 4 \
  --certs target/https-repro/certs --cases "$CASES" --rounds 3 --duration 4 \
  --record-failures --output target/https-repro/formal.json
# 同一参数改 --cases h2_long_wave_1024 --rounds 1 测长波次；
# 默认对照改 --after-shards 1，选 h2_json_hot_32,h2_json_hot_256,h2_sse_paced_256。
# 每次使用新的 output 名称，脚本拒绝覆盖既有 artifact 目录。
```

验证已实际通过：

- 全 workspace/all-targets：all-features Clippy 和 no-default-features Clippy（`-D warnings`）；Debug all-features **276** 测试、no-default **102** 测试，串行执行。
- Release kernel JSON/protocols **45** 测试、core modules **10** 测试。
- Python **37** 测试、Go **2** 测试、共享内核依赖边界检查、Rust fmt；新增的共享建连/取消/响应体不占建连名额、同路径 CA 轮换、H2 ready-tail/零帧/超时/容量边界测试通过。
- 两版 TLS 负向检查、语义和实际协议/peer 限额检查通过；**基线高频 H2 的计量错误不是“检查全部通过”**，其样本明确不排名。
- 两份源码补丁重放后与最终源码逐字节一致。记录见 `docs/benchmarks/https-validation-2026-10-17.json`。

原始最终数据：`docs/benchmarks/https-2026-10-17.json`（逐轮、错误示例、实际连接/TLS/CPU/RSS、三组相同二进制/harness/CA 摘要）。历史明文/SSE 报告未修改。未实测 Linux/Windows、真实服务商或持续大规模连接抖动，不作这些环境的性能或稳定性保证。
