# Rust AI 网关：相同 HTTPS 上游的跨项目 benchmark

测试日期：2026-10-17（Asia/Shanghai）。正式开始：2026-10-17T16:00:00.717090+08:00；报告生成：2026-10-17T16:43:50.626976+08:00。

## 结论范围

本轮是**同机、相同本地 HTTPS mock、相同业务输入/输出语义**的 restai / agentgateway / TensorZero 产品路径对照，不是官方跑分拼接。restai 默认与 4 池必须分开看：

- H1 短 JSON、C32：restai 默认 31,643.0 vs agentgateway 23,416.9 RPS，吞吐差 **+35.1%**。
- H2 短 JSON、C32：restai 默认 27,947.4 vs agentgateway 21,349.6 RPS，差 **+30.9%**。
- H2 每连接限 32 流 + 20ms 模拟处理、C256：默认 restai **-34.9%**，并非领先；显式 4 池则 **+89.6%**。连接数为默认 2、4池 8、agentgateway 3，不能把增加资源后的收益全部归因于单请求实现更快。
- peer32 定速 H2 SSE、C1024：默认 restai 相对 agentgateway **-81.7%**；4池为 **-25.3%**，并不是所有高并发场景都领先。
- 下游预建连接、上游仍冷TLS的单波次隔离对照中，四者均1024成功/零错误：restai 默认 **224.76s**、4池 **64.36s**，agentgateway **32.23s**、TensorZero **32.82s**。4池仍耗时约为agentgateway的 **2.00倍**，本轮没有掩盖这项长流容量差距。
- SSE 依负载分化：高频短流先看错误率，定速流看排队和 TTFT，长 burst 看单流吞吐和 CPU，长波次看真实并行容量。不存在本轮所有场景的统一赢家。
- Helicone 原版在本机未能使用进程内私有 CA 通过正向握手；**没有关闭验证，也没有以 0 RPS 惩罚或判输**。这不意味着它不支持正常公共 CA HTTPS。

**测试版本边界**：本任务没有改动 restai 生产源码，使用固定二进制 SHA256 `721757656c9724251f47fec84803e3053fb52ca9b67e8d7fa9879f69c586b8de`。归档审计时，当前工作区相对冻结源码清单已有 31 个文件发生变化；这些并行/后续改动被完整保留，**未纳入本轮测试**，不能将本报告视为当前工作区重新构建后的性能结果。详细文件摘要见 validation JSON 的 `final_audit.workspace_scope_audit`。也没有把前一轮 restai 自身 A/B 的数值直接拿来与本轮新跑的对手混算。

## 1. 固定版本、构建与 CA 接入

| 产品 | 实际被测版本/构建 | 私有 CA 接入 |
|---|---|---|
| restai | 0.1.0，上轮最终优化 Release；rustc 1.95.0；thin LTO，codegen-units=1 | 原生 `upstream_ca_file`；分别测 1池/worker、4池/worker |
| agentgateway | v1.6.0，commit `ea5608642b9d5c94c5baf5fd9f2f9849b808e963`，官方 ARM64 Release；发行包自报 rustc 1.99.0、aws-lc-rs | 原生 `llm.models[].backendTLS.root` |
| TensorZero | 2026.6.0，固定提交 `62eb8f63e8ec62018d70420dbf1a8c5d1c026315`，同锁文件、`performance` fat-LTO/codegen-units=1 重新编译 | **CA-only 补丁**；HTTP client 创建时读 `TENSORZERO_BENCH_CA_FILE`，追加根证书，不改变平台验证器、依赖、连接池/重试/转换策略 |
| Helicone | v0.2.0-beta.30 官方 ARM64 二进制 | 设置 SSL_CERT_FILE 仍拒绝本地 CA；本轮未另做源码改造/系统信任变更，因此不进入计时矩阵 |

延用上一轮固定版本，**不宣称所有项目的最新 HEAD 已测试**。各产品编译器、TLS 后端和内置职责并不完全相同；这是这些可运行版本的产品路径性能，不能归结成 Rust 语言或纯密码学实现排名。

TensorZero 的修改已逐文件与固定源码压缩包比对：只有 `crates/tensorzero-http/src/lib.rs` 一处增加 CA 加载，Cargo.lock 未改；补丁为 `docs/benchmarks/https-tensorzero-ca-2026-10-17.patch`。原版在 macOS 平台验证器下不读取 SSL_CERT_FILE，本轮原版握手失败/零上游 POST 的预检保存在 `target/https-gateway-bench/trust-probes.json`。CA-only 不是上游正式发行功能，报告不把它标成未经修改的原版。

| 二进制 | SHA256 |
|---|---|
| restai 默认 1池/worker | `721757656c9724251f47fec84803e3053fb52ca9b67e8d7fa9879f69c586b8de` |
| agentgateway | `6cebe8bd57262edce23a65a376d2f5a27b97cdfef609740642edbe75e1e9c685` |
| TensorZero + CA-only | `41bd76dd843aa1558459f66e781ec5f8e389a789d56936b6564d64c873a125c3` |
| Go HTTPS mock/load generator | `b05d956112058924499186dd628b74d39b0c241fe9d02256a9a9cec444799272` |

完整来源/构建命令/旧官方发行校验记录：`docs/benchmarks/https-rust-gateways-provenance-2026-10-17.json`。

## 2. 方法和公平性边界

- Apple M1 Pro、8 核、32 GiB；macOS-27.0.1-arm64-arm-64bit-Mach-O；Go 1.27.1。网关数据面 2 worker；mock/load generator 各 GOMAXPROCS=2。无 CPU 绑核、无严格系统 CPU 配额；产品控制面、统计、blocking 线程可能额外存在。
- **下游 HTTP/1.1；上游真实 TLS1.3 + ALPN H1/H2**。服务端强制协议并校验实际记录；不是下游 HTTPS 或公网 RTT 测试。
- 复用上轮 `benchmark_https.py` 的全部 14 场景定义：13 类主矩阵 × 3 轮 × 4 产品配置 = **156 个尝试**；1024 长流另 1 波/配置；Direct 3 场景各 3 轮。主矩阵、原冷波次与Direct批次的证书、bench二进制、harness摘要相同。后续下游预连接隔离对照另有明确工具版本，不与主矩阵混算。
- 主矩阵 harness 只给 load generator 增加产品要求的模型命名空间、Direct HTTPS CA/H2 支持，并在证书生成时补齐 AKI 以兼容严格验证；**mock 的 JSON、delta、输出节奏、终止 frame 策略未改变**。每个产品看到相同固定上游模型 mock-model、256 B 用户文本、32768 token limit、同 stream 模式。
- OpenAI 客户端；JSON 为 OpenAI→OpenAI，SSE 转换为 Anthropic→OpenAI。TensorZero 的模型前缀是产品要求，不把前缀差异当业务内容变化。每场景保存完整响应与上游请求，检查文本/编号顺序、finish、DONE、累计 usage、模型、消息、token limit、路径、stream、实际 HTTP/TLS 协议。
- 主负载每样本同 client 预热 1s并 drain，barrier 后测量 4s；冷波次/长波次无预热。固定并发 closed-loop，截止后等在途完成，RPS 分母包含 drain。不是开放到达率、生产最大可持续 QPS 或校正 coordinated omission 后的 SLA。
- 每样本新 gateway/mock、独立 HOME/XDG、日志 off、子进程 FD=8192；轮间旋转并反转顺序。没有真实 API 密钥、付费模型请求、外部观测落库/缓存；也没有修改或停止用户其他程序。正式计量期间无并行编译。
- restai 的全局/路由/origin 准入 4096、body 预算1GiB；保留对手原生池策略，不用限制对手资源来制造优势。**2 worker 不等于相同线程数，4池也不等于相同连接预算**；实际连接/CPU/RSS必须一起读。
- 两版 restai 和两个计时对手均先验证：信任测试 CA 后成功；不信任 CA 与错误 SAN/hostname 必须失败，且零上游 POST。没有 insecure、没有主机名豁免、没有安装系统证书。Helicone 正向握手失败单列。
- 失败请求/预热错误不重跑、不从数据删除；有稳态错误、缺轮次、非等价输出、协议不一致或请求计数不一致的单元格不排名。表中的“—”不等于 0 RPS。预热错误独立列出，稳态排名不代表冷启动可靠性。
- 验证每个零错误计量请求恰对应一个上游 POST，不把缓存/额外计费重试混入排名。SSE 完整解析在计时前/后，计时循环逐响应做轻量完整性检查。
- 32 个 delta×10ms 为定速流；长流为32×1s。20ms 是模拟上游处理等待，**不是网络 RTT**；没有丢包/公网/带宽限制实验。
- CPU 是网关进程 user+system/成功请求，不含 mock/负载器；RSS 每50ms采样，不是硬峰值或泄漏测试。p99 是逐轮 p99 的中位数，不合并 histogram。暖池、冷波次、单流吞吐、长流容量不混成总分。
- 不强制所有产品相同 TLS cipher/key-exchange 实现；TLS 后端/编译策略的差异属于被测产品路径。冷启动只指新 gateway/mock，不是清空系统 trustd/所有缓存；不能把冷波次差距完全归因于密码学算法。

## 3. 完整主矩阵

### 吞吐 RPS（仅零计量错误且等价输出的完整三轮）

| 场景 | restai 默认 | restai 4池 | agentgateway | TensorZero + CA-only |
|---|---:|---:|---:|---:|
| H1 JSON / C32 | 31,643.0 | 31,956.0 | 23,416.9 | 16,609.2 |
| H1 JSON / C256 | 34,281.4 | 33,552.0 | 25,435.7 | 16,711.5 |
| H2 JSON / C32 | 27,947.4 | 25,083.9 | 21,349.6 | 15,161.0 |
| H2 JSON / C256 | 38,265.3 | 27,501.7 | 25,788.6 | 17,144.3 |
| H2 JSON / C1024 | 40,142.7 | 36,420.1 | 24,247.0 | 16,383.7 |
| H2 JSON / C256 / peer32 / 处理20ms | 2,891.6 | 8,422.9 | 4,441.5 | 4,261.5 |
| H1 定速 SSE 直通 / C256 | 716.8 | 712.5 | 708.6 | 718.8 |
| H2 即时短 SSE 转换 / C32 | 26,327.5 | 23,360.9 | 12,419.4 | — |
| H2 即时短 SSE 转换 / C256 | — | 27,210.0 | 13,698.7 | — |
| H2 定速 SSE 转换 / C256 / peer32 | 133.2 | 528.7 | 224.9 | 224.9 |
| H2 定速 SSE 转换 / C1024 / peer32 | 148.6 | 607.6 | 813.6 | 805.8 |
| H2 20,000 delta burst 转换 / C1 | 65.4 | 65.7 | 32.2 | 9.7 |

### 完整响应 p99（ms，三轮 p99 的中位数）

| 场景 | restai 默认 | restai 4池 | agentgateway | TensorZero + CA-only |
|---|---:|---:|---:|---:|
| H1 JSON / C32 | 2.16 | 2.11 | 2.90 | 3.42 |
| H1 JSON / C256 | 10.25 | 12.76 | 19.12 | 25.21 |
| H2 JSON / C32 | 1.87 | 2.03 | 2.52 | 3.33 |
| H2 JSON / C256 | 10.46 | 11.46 | 17.44 | 26.13 |
| H2 JSON / C1024 | 36.77 | 43.30 | 135.10 | 200.89 |
| H2 JSON / C256 / peer32 / 处理20ms | 154.64 | 45.07 | 84.32 | 90.24 |
| H1 定速 SSE 直通 / C256 | 371.95 | 376.58 | 374.35 | 371.62 |
| H2 即时短 SSE 转换 / C32 | 2.19 | 2.42 | 4.06 | — |
| H2 即时短 SSE 转换 / C256 | — | 13.10 | 29.75 | — |
| H2 定速 SSE 转换 / C256 / peer32 | 2,771.61 | 777.60 | 1,553.39 | 1,549.02 |
| H2 定速 SSE 转换 / C1024 / peer32 | 7,359.68 | 1,974.60 | 1,578.73 | 1,595.25 |
| H2 20,000 delta burst 转换 / C1 | 11.86 | 11.57 | 27.34 | 99.11 |

### restai 相对对手的吞吐差距

正数为 restai 吞吐更高，负数为更低；不是延迟增减，也不是“快了几倍”的混用。

| 场景 | 默认 vs agentgateway | 4池 vs agentgateway | 默认 vs TensorZero | 4池 vs TensorZero |
|---|---:|---:|---:|---:|
| H1 JSON / C32 | +35.1% | +36.5% | +90.5% | +92.4% |
| H1 JSON / C256 | +34.8% | +31.9% | +105.1% | +100.8% |
| H2 JSON / C32 | +30.9% | +17.5% | +84.3% | +65.5% |
| H2 JSON / C256 | +48.4% | +6.6% | +123.2% | +60.4% |
| H2 JSON / C1024 | +65.6% | +50.2% | +145.0% | +122.3% |
| H2 JSON / C256 / peer32 / 处理20ms | -34.9% | +89.6% | -32.1% | +97.7% |
| H1 定速 SSE 直通 / C256 | +1.1% | +0.6% | -0.3% | -0.9% |
| H2 即时短 SSE 转换 / C32 | +112.0% | +88.1% | — | — |
| H2 即时短 SSE 转换 / C256 | — | +98.6% | — | — |
| H2 定速 SSE 转换 / C256 / peer32 | -40.8% | +135.1% | -40.8% | +135.1% |
| H2 定速 SSE 转换 / C1024 / peer32 | -81.7% | -25.3% | -81.6% | -24.6% |
| H2 20,000 delta burst 转换 / C1 | +103.0% | +103.9% | +575.6% | +578.6% |

## 4. 连接预算、CPU 与 RSS

| 场景 | 产品 | CPU ms/成功请求 | 采样 RSS MiB | 计量结束上游连接数 |
|---|---|---:|---:|---:|
| H1 JSON / C32 | restai 默认 1池/worker | 0.056 | 11.6 | 34 |
| H1 JSON / C32 | restai 显式 4池/worker | 0.056 | 11.9 | 43 |
| H1 JSON / C32 | agentgateway | 0.079 | 34.8 | 32 |
| H1 JSON / C32 | TensorZero + CA-only | 0.114 | 43.5 | 35 |
| H2 JSON / C32 | restai 默认 1池/worker | 0.063 | 10.6 | 2 |
| H2 JSON / C32 | restai 显式 4池/worker | 0.070 | 11.2 | 8 |
| H2 JSON / C32 | agentgateway | 0.086 | 33.1 | 1 |
| H2 JSON / C32 | TensorZero + CA-only | 0.121 | 43.7 | 1 |
| H2 JSON / C256 / peer32 / 处理20ms | restai 默认 1池/worker | 0.086 | 21.8 | 2 |
| H2 JSON / C256 / peer32 / 处理20ms | restai 显式 4池/worker | 0.062 | 24.1 | 8 |
| H2 JSON / C256 / peer32 / 处理20ms | agentgateway | 0.123 | 56.1 | 3 |
| H2 JSON / C256 / peer32 / 处理20ms | TensorZero + CA-only | 0.146 | 98.8 | 3 |
| H2 定速 SSE 转换 / C1024 / peer32 | restai 默认 1池/worker | 1.141 | 46.2 | 2 |
| H2 定速 SSE 转换 / C1024 / peer32 | restai 显式 4池/worker | 0.659 | 51.1 | 8 |
| H2 定速 SSE 转换 / C1024 / peer32 | agentgateway | 0.746 | 120.1 | 11 |
| H2 定速 SSE 转换 / C1024 / peer32 | TensorZero + CA-only | 0.817 | 297.3 | 11 |
| H2 20,000 delta burst 转换 / C1 | restai 默认 1池/worker | 10.562 | 10.2 | 2 |
| H2 20,000 delta burst 转换 / C1 | restai 显式 4池/worker | 10.519 | 10.7 | 4 |
| H2 20,000 delta burst 转换 / C1 | agentgateway | 29.683 | 32.7 | 1 |
| H2 20,000 delta burst 转换 / C1 | TensorZero + CA-only | 137.975 | 76.5 | 1 |

### 轮间吞吐范围

| 场景 | 产品 | 三轮最低 RPS | 三轮最高 RPS |
|---|---|---:|---:|
| H1 JSON / C32 | restai 默认 1池/worker | 27,591.6 | 32,692.6 |
| H1 JSON / C32 | restai 显式 4池/worker | 31,690.8 | 32,636.9 |
| H1 JSON / C32 | agentgateway | 22,583.8 | 24,208.9 |
| H1 JSON / C32 | TensorZero + CA-only | 16,261.6 | 17,040.7 |
| H2 JSON / C32 | restai 默认 1池/worker | 27,780.8 | 28,066.5 |
| H2 JSON / C32 | restai 显式 4池/worker | 25,067.2 | 26,180.4 |
| H2 JSON / C32 | agentgateway | 21,317.7 | 21,363.9 |
| H2 JSON / C32 | TensorZero + CA-only | 14,812.0 | 15,399.8 |
| H2 JSON / C256 / peer32 / 处理20ms | restai 默认 1池/worker | 2,706.8 | 2,939.1 |
| H2 JSON / C256 / peer32 / 处理20ms | restai 显式 4池/worker | 8,400.6 | 9,339.1 |
| H2 JSON / C256 / peer32 / 处理20ms | agentgateway | 4,246.6 | 4,446.6 |
| H2 JSON / C256 / peer32 / 处理20ms | TensorZero + CA-only | 4,110.1 | 4,462.2 |
| H2 定速 SSE 转换 / C1024 / peer32 | restai 默认 1池/worker | 139.1 | 153.8 |
| H2 定速 SSE 转换 / C1024 / peer32 | restai 显式 4池/worker | 603.6 | 618.9 |
| H2 定速 SSE 转换 / C1024 / peer32 | agentgateway | 807.8 | 821.7 |
| H2 定速 SSE 转换 / C1024 / peer32 | TensorZero + CA-only | 785.2 | 807.6 |
| H2 20,000 delta burst 转换 / C1 | restai 默认 1池/worker | 64.2 | 65.7 |
| H2 20,000 delta burst 转换 / C1 | restai 显式 4池/worker | 65.1 | 65.8 |
| H2 20,000 delta burst 转换 / C1 | agentgateway | 32.0 | 32.3 |
| H2 20,000 delta burst 转换 / C1 | TensorZero + CA-only | 9.6 | 9.8 |

几百分点或区间重叠的差异不判为稳定架构胜负；本机背景负载没有隔离。完整逐轮负载、CPU、连接和所有场景范围见 JSON。

## 5. 冷 TLS 波次与 1024 长流

| H1 冷 32 请求完整波次（3轮中位） | restai 默认 | restai 4池 | agentgateway | TensorZero + CA-only |
|---|---:|---:|---:|---:|
| 全部完成 ms | 11.05 | 10.72 | 37.95 | 50.73 |
| 完成 p99 ms | 10.78 | 10.55 | 37.85 | 50.49 |
| CPU ms/成功请求 | 0.351 | 0.376 | 1.270 | 1.417 |

H1冷场景是全新进程32请求单波、上游每响应关闭连接。仅比较波次完成耗时，**不把 32/elapsed 宣传成持续新建 TLS 吞吐**。子10–50ms波次的RSS采样尤其可能漏峰；本轮未完成持续 H1 churn / resumption 容量测试。

| 1024 个约32秒 SSE，peer128，单波次 | restai 默认 | restai 4池 | agentgateway | TensorZero + CA-only |
|---|---:|---:|---:|---:|
| 全部完成 s | —（不完整成功） | 64.29 | —（不完整成功） | —（不完整成功） |
| 完成 p99 s | —（不完整成功） | 64.25 | —（不完整成功） | —（不完整成功） |
| 首文本 p99 s | —（不完整成功） | 33.16 | —（不完整成功） | —（不完整成功） |
| 采样 RSS MiB | —（不完整成功） | 58.3 | —（不完整成功） | —（不完整成功） |
| 峰值活跃上游请求 | —（不完整成功） | 1000 | —（不完整成功） | —（不完整成功） |
| 单连接峰值活跃请求 | —（不完整成功） | 128 | —（不完整成功） | —（不完整成功） |
| 结束上游连接数 | —（不完整成功） | 8 | —（不完整成功） | —（不完整成功） |
| 计量成功 | 930 | 1024 | 610 | 301 |
| 计量错误 | 94 | 0 | 414 | 723 |

有错误或请求未全部成功的配置只列成功/失败数，完成时间和延迟标为不可比，不用成功子集假装完成1024请求。

此项每配置只有 **1 个波次尝试**，不是3轮中位数，也不推断生产 p99。全程实际峰值和连接数比“开了几个配置分片”更重要；本机 worker/连接分配不均会把少量请求推到下一32秒波次。零错误不等于容量相同。

### 分离下游 accept 突发的补充长流对照

原冷波次的错误示例明确涉及 loadgen→gateway TCP reset，因此没有丢弃重跑同一冷波次，而是新增了**不同定义**的隔离对照：以每2ms一个的节奏预建1024个下游TCP连接（不发送HTTP），计量前必须核对上游POST=0；随后同步发送相同的32秒SSE请求，包含上游TLS、连接池选择、排队和完整输出。每行还核对1024 socket全用完、零fallback dials。这样消除下游同步建连突发，但并未预热上游或取消其TLS开销。

| 下游预建1024 TCP、上游冷 TLS（单波次） | restai 默认 | restai 4池 | agentgateway | TensorZero + CA-only |
|---|---:|---:|---:|---:|
| 全部完成 s | 224.76 | 64.36 | 32.23 | 32.82 |
| CPU ms/成功请求 | 1.021 | 0.924 | 1.101 | 1.965 |
| 采样 RSS MiB | 53.3 | 51.2 | 123.4 | 315.9 |
| 峰值活跃上游请求 | 256 | 587 | 1024 | 1024 |
| 结束上游连接数 | 0 | 8 | 11 | 11 |
| 成功请求 | 1024 | 1024 | 1024 | 1024 |
| 错误请求 | 0 | 0 | 0 | 0 |
| 计量新TLS连接（携带POST） | 2 | 8 | 11 | 12 |

这组补测实际新建并携带POST的TLS连接为2/8/11/12；长波次结束的live计数可能因90秒池idle eviction变为0，不代表没有用连接。观测到restai4池峰值活跃仅587，而两个对手达到1024；这与worker-local池在下游连接分配不均时不能跨worker借用名额的限制相符，但没有逐worker分布profile，不能精确归因全部差距。

这项每配置只有1波，setup不计入耗时，**不能与原冷波次混算中位数或说成更可靠的相同重复实验**。预建下游连接也会改变worker亲和性/请求分配，restai的worker-local池在分配不均时可能多出32秒波次；没有逐worker profile，不能把时间差全归因于TLS或某一算法。若补充项仍有错误，同样不排名。

为支持此补测，工具增加了可选 `--downstream-preconnect`，不改变默认负载；主矩阵/原冷波次/Direct使用原先冻结的bench与harness，补测使用另一个明确记录摘要的bench。原工具快照 `docs/benchmarks/https-rust-gateways-formal-harness-2026-10-17.tar.gz` 与新增setup补丁 `docs/benchmarks/https-preconnect-harness-2026-10-17.patch` 随报告保留，原156个样本没有重跑或替换。

### 定速/大流的首文本延迟

| 场景 | 产品 | 文本 TTFT p50 ms | 文本 TTFT p99 ms |
|---|---|---:|---:|
| H1 定速 SSE 直通 / C256 | restai 默认 1池/worker | 13.21 | 17.86 |
| H1 定速 SSE 直通 / C256 | restai 显式 4池/worker | 13.47 | 20.61 |
| H1 定速 SSE 直通 / C256 | agentgateway | 13.16 | 19.64 |
| H1 定速 SSE 直通 / C256 | TensorZero + CA-only | 13.24 | 26.46 |
| H2 定速 SSE 转换 / C256 / peer32 | restai 默认 1池/worker | 810.29 | 2388.55 |
| H2 定速 SSE 转换 / C256 / peer32 | restai 显式 4池/worker | 17.26 | 398.07 |
| H2 定速 SSE 转换 / C256 / peer32 | agentgateway | 776.79 | 1170.84 |
| H2 定速 SSE 转换 / C256 / peer32 | TensorZero + CA-only | 774.23 | 1172.08 |
| H2 定速 SSE 转换 / C1024 / peer32 | restai 默认 1池/worker | 4597.55 | 6974.00 |
| H2 定速 SSE 转换 / C1024 / peer32 | restai 显式 4池/worker | 1184.29 | 1592.29 |
| H2 定速 SSE 转换 / C1024 / peer32 | agentgateway | 795.09 | 1193.45 |
| H2 定速 SSE 转换 / C1024 / peer32 | TensorZero + CA-only | 799.03 | 1212.98 |
| H2 20,000 delta burst 转换 / C1 | restai 默认 1池/worker | 0.53 | 0.96 |
| H2 20,000 delta burst 转换 / C1 | restai 显式 4池/worker | 0.53 | 0.84 |
| H2 20,000 delta burst 转换 / C1 | agentgateway | 0.64 | 0.83 |
| H2 20,000 delta burst 转换 / C1 | TensorZero + CA-only | 1.21 | 2.01 |

TTFT 从发起请求到首段文本 body 字节，不把响应头、role、心跳当首文本。受限高并发中它主要体现等待 stream 名额的时间。

## 6. 错误与不排名项

| 场景 | 产品 | 计量成功 / 失败 | 计量失败率 | 预热失败 | 是否参与稳态排名 |
|---|---|---:|---:|---:|---|
| H2 JSON / C1024 | TensorZero + CA-only | 195,865 / 0 | 0.0000% | 2,788 | 稳态可比，预热错误另列 |
| H2 JSON / C256 / peer32 / 处理20ms | agentgateway | 53,568 / 0 | 0.0000% | 31 | 稳态可比，预热错误另列 |
| H1 定速 SSE 直通 / C256 | agentgateway | 9,216 / 0 | 0.0000% | 122 | 稳态可比，预热错误另列 |
| H1 定速 SSE 直通 / C256 | TensorZero + CA-only | 9,216 / 0 | 0.0000% | 23 | 稳态可比，预热错误另列 |
| H2 即时短 SSE 转换 / C32 | TensorZero + CA-only | 77,804 / 35 | 0.0450% | 0 | 不排名 |
| H2 即时短 SSE 转换 / C256 | restai 默认 1池/worker | 340,707 / 282 | 0.0827% | 119 | 不排名 |
| H2 即时短 SSE 转换 / C256 | TensorZero + CA-only | 66,701 / 122 | 0.1826% | 0 | 不排名 |
| H2 定速 SSE 转换 / C256 / peer32 | agentgateway | 3,648 / 0 | 0.0000% | 64 | 稳态可比，预热错误另列 |
| H2 定速 SSE 转换 / C1024 / peer32 | agentgateway | 13,392 / 0 | 0.0000% | 314 | 稳态可比，预热错误另列 |
| H2 定速 SSE 转换 / C1024 / peer32 | TensorZero + CA-only | 13,290 / 0 | 0.0000% | 1,649 | 稳态可比，预热错误另列 |

| 产品 | 正式+长波次计量成功 | 计量失败 | 预热失败 |
|---|---:|---:|---:|
| restai 默认 1池/worker | 2,766,316 | 376 | 119 |
| restai 显式 4池/worker | 2,610,249 | 0 | 0 |
| agentgateway | 1,838,382 | 414 | 531 |
| TensorZero + CA-only | 1,206,412 | 880 | 4,460 |

预热错误也不能全部称作‘上游 TLS 错误’：本轮示例里 agentgateway 有上游 H2 REFUSED_STREAM，TensorZero 还有 loadgen→网关的 TCP connect/read reset。1024 同步冷建连会混入监听/accept 队列和客户端负载器的影响；本轮没有把它们逐个隔离，不能据此宣称某产品在一般生产部署不可靠。

上表请求总数不能跨负载拿来做总性能排名。原始失败例、暖机统计和每轮 valid_for_comparison 全部保留。单池 restai 的高频小帧边界仍在；TensorZero/agentgateway 的任何错误也采用相同规则，不把未满足协议等价条件的高速结果算作赢家。

## 7. 从源码与观测能说明什么

1. **短请求的处理成本**：结合 CPU/请求、RPS 和 RSS，restai 在多个短 JSON/SSE 样本上有更低的产品路径成本。源码中其无 hook 同协议 JSON 可直接共享已知长度响应；对手仍有模型路由/协议规范化/内部统计等职责。但本轮没有逐函数 profile，不能把所有差距定量归因于某个 parser、分配器或拷贝操作，也不是等功能组件逐行剥离的实验。
2. **高并发 H2 不能忽略池策略**：agentgateway v1.6.0 有自定义 agent-pool，不是简单复用一个 reqwest Client；源码按连接负载/预估容量找可用连接，默认预估 HTTP2 capacity=100。TensorZero 的 TensorzeroHttpClient 按每 Client 100 个 outstanding 请求懒创建多个 Client。restai 默认每 worker 一池；本轮 opt-in 为每 worker 固定4池轮询。三者资源分配不同，解释高并发差距时必须看实测连接数、活跃请求峰值和 peer 上限，不能说“都是 Rust，所以 TLS 性能应相同”。
3. **peer32 不是唯一真实部署**：这个压力场景能暴露排队，但不代表所有服务商都限制32流；peer128长波次和peer256即时JSON的排名可能不同。更多物理连接也可能被真实服务商的账号/连接限额禁止。
4. **单流 vs 并行容量分开**：20,000 delta 的 C1 burst 更适合看转码/封包处理成本；多开空闲连接不应被解释为单流算法加速。32秒长波次则更适合看池的扩展和 worker 分配。
5. **TLS 并非本轮唯一瓶颈**：暖连接场景里大部分握手已经在预热前完成。暖池 RPS差不等于握手密码学差；反过来冷32请求也不能外推出持久 SSE 的吞吐差距。

参考固定源码位置：agentgateway `crates/pool/src/pool.rs` / `client.rs`；TensorZero `crates/tensorzero-http/src/lib.rs`；restai `src/gateway_runtime/src/gateway/engine/transport.rs` / `upstream.rs`。这是基于本轮固定版本源码的解释，不声称最新上游仍采用完全相同实现。

## 8. Direct 设备余量对照

| Direct HTTPS 设备对照 | RPS | p99 ms | mock CPU cores | loadgen CPU cores |
|---|---:|---:|---:|---:|
| H1 JSON / C32 | 67,657.7 | 1.33 | 1.72 | 1.93 |
| H2 JSON / C32 | 32,184.8 | 2.17 | 1.31 | 1.44 |
| H2 20,000 delta burst 转换 / C1 | 108.6 | 5.94 | 0.56 | 0.92 |

Direct 从同一个 Go load generator 直接 HTTPS 连接 OpenAI mock；转换负载仍用 OpenAI 响应作为客户端侧设备对照，不将它与 Anthropic转换结果相减来推导精确开销。Direct 与网关下游 HTTP→上游 HTTPS 不同，不能作为第五个网关排名。

## 9. 验证、限制与复现

- Go 3项测试（含 -race）、go vet、Python 42项方法学/现有脚本测试通过。正负向证书、完整业务语义、实际协议、peer单连接限额和成功请求计数均被验证；**这不代表有错误的性能样本通过了稳定性验收**。
- TensorZero CA-only 构建成功，改动包的 fmt 与 all-targets/all-features 严格 Clippy通过；全仓 Clippy 因离线缺 `aligned 0.4.3` 未完成，nextest未安装。改动包2项单元测试1通过/1失败：并发助手测试遇到本地 TCP ConnectionReset（CA环境变量未设置、HTTP路径），未完成原因隔离，**不宣称第三方完整测试通过**。记录见 `docs/benchmarks/https-tensorzero-validation-2026-10-17.json`。
- 补充预连接模式复用了相同的测量循环、fixture和业务请求，仅增加计时前TCP setup；Go race/vet和42项Python测试再次通过，并有每行运行时完整性断言。
- 本任务未改 restai 生产源码，未重跑其全量 Rust 测试；仅使用已核验 SHA256 的冻结二进制。当前工作区已有并行/后续生产改动，未测试这些改动，也未对它们运行或声称通过全仓 fmt/Clippy。上轮检查记录仍单独保留；没有修改历史明文 HTTP 或 restai 自身 HTTPS A/B 报告。
- 归档审计再次核验全部冻结二进制、TensorZero 锁文件、主矩阵源码快照及补丁；主矩阵快照加 preconnect 补丁可精确重放到当前本任务脚本。173 个计量记录全部保留，结果和当前工作区的版本边界见 validation JSON。
- 没有真实模型/公网、Linux/Windows、开放环路SLO、长时间RSS soak、TLS入口终止、持续TLS churn或多租户/持久化观测实验；不作这些环境的性能/稳定性保证。

在仓库根目录，准备相同固定二进制；TensorZero按记录的固定源/锁文件加 CA-only patch，用 performance profile重建：

```sh
mkdir -p target/https-gateway-repro
# 本机已固定 Go 1.27.1；其他机器请指定同版本工具链路径。
GO_BIN=target/gateway-bench/go-toolchain/bin/go
"$GO_BIN" version
GOTOOLCHAIN=local GOPROXY=off GOSUMDB=off "$GO_BIN" build -o target/https-gateway-repro/bench scripts/https_bench.go
target/https-gateway-repro/bench -mode=cert -cert-dir=target/https-gateway-repro/certs
python3 scripts/benchmark_https_gateways.py \
  --bench target/https-gateway-repro/bench \
  --restai target/https-bench/restai-after-final \
  --agentgateway target/gateway-bench/agentgateway-darwin-arm64 \
  --tensorzero target/https-gateway-bench/tensorzero-ca \
  --certs target/https-gateway-repro/certs \
  --kinds restai,restai_sharded,agentgateway,tensorzero \
  --rounds 3 --duration 4 --output target/https-gateway-repro/formal.json
# 长波次追加 --cases h2_long_wave_1024 --rounds 1，使用新的 --output。
# Direct 追加 --kinds direct --cases h1_json_hot_32,h2_json_hot_32,h2_sse_burst_1。
# 隔离下游建连的长波次追加 --downstream-preconnect --cases h2_long_wave_1024 --rounds 1。
# Go工具实际版本1.27.1；脚本拒绝覆盖既有artifact目录。
```

上述命令使用当前包含可选预连接模式的工具；默认测量逻辑不变，但工具 SHA256 与主矩阵不同。若需严格复现原主矩阵工具字节，应在独立目录解压冻结 harness 压缩包并使用其中的脚本，不覆盖当前仓库。

永久原始数据：`docs/benchmarks/https-rust-gateways-2026-10-17.json`。完整本机配置、日志、响应、实际请求和预检：`target/https-gateway-bench/`（ignored，不包含在永久数据中；删除 target 会丢失这些本机细节）。证书私钥仅在ignored目录、权限0600，不随报告提交。所有结果以本轮实测数值为准，不与历史不同硬件/负载/版本结果拼接。
