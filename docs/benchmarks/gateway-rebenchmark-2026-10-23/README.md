# 网关 HTTP benchmark：代码清理前／后

日期：2026-10-23（Asia/Shanghai）。本轮只测量，不修改生产代码，不恢复已撤回的 QuickJS 实验。

## 结论

- **没有测出整体性能提升，不能宣布零回归。** 四个 JS 场景首批吞吐差异约 -1% 到 +1%；isolated SSE 独立复测为 +2.0%，不足以宣布稳定加速。
- **原生短直通存在需要保留的负向信号。** 首批小 JSON／短 SSE 直通分别 -11.6%／-11.1%；独立五轮复测仍为 -4.3%／-6.0%，不能用其他场景的正向样本抵消。复测 CPU／请求分别约 +1.1%／+4.0%。
- 原生跨协议小 JSON／短 SSE 主测分别 +2.2%／+0.2%；长 burst 直通／转换分别 +0.9%／-1.6%；定速流约 ±0.3%。这些是本机观察，不是稳定加速承诺。
- JS isolated SSE 的 p99 首批 10.350 → 13.034 ms；五轮复测 13.120 → 10.975 ms，**首批尾延迟恶化未稳定复现**。JS request inline 和 SSE inline 首批 p99 也有上升，未各自增加独立复测；不能据吞吐接近宣称尾延迟全部无回归。
- **环境限制：** 8 个逻辑 CPU，计时样本的一分钟 load average 为 9.00–85.08。load average 不是 CPU 使用率。本轮没有独占 CPU、绑核或频率／温度控制，因此负向差异与具体清理点的因果关系尚未定位，也不能仅凭这些样本确定是链接布局、调度或其他系统因素。

## 对照与构建

- before：紧邻本轮清理之前的工作区，不是 git HEAD，也不是 10 月 21 日的历史版本。645 份源码按清理前 SHA256 manifest 验证，保留当时其他工作区修改。
- after：当前工作区的冻结快照，646 份文件；差异仅为清理计划中的 10 个已有文件和新增 host_json.rs。
- 两者均无 javascript-native-input／javascript-owned-subtrees 实验。默认 features（protocols、javascript、local-tokenizers），仓库 release profile：thin LTO、codegen-units=1、strip=true。
- 初次 after 共享 target 构建误复用了 before 缓存；相同二进制哈希在任何测量前被发现并废弃。正式 after 在独立空 target 目录重编译，depfile 验证包含 after 的 host_json.rs 且没有 before-source 引用。正式新旧构件 SHA256 不同。
- 硬件／平台：Apple M1 Pro；macOS-27.0.1-arm64-arm-64bit-Mach-O。
- 工具链：rustc 1.95.0 (59807616e 2026-04-14)；go version go1.24.4 darwin/arm64。

| 构件 | SHA256 |
| --- | --- |
| bench | `e9f4c4a24bae6cac9f381269544faedd0d4f13a5c025531244af9efaa7df2f68` |
| restai-before | `f118bbed21662753e01d08a3bbf1672b717b3ee665de25be1f2fc3b1509be875` |
| restai-after | `8f22629aa81d35e87c77a92b5d4631f5ac07b5a913d10f6efdd8ff6f4dd2f166` |

## 方法和计量边界

- 真实 HTTP/1.1 keep-alive，独立 Go mock／负载器进程，仅 127.0.0.1，无公网／真实模型／付费 API。网关 worker=2，mock GOMAXPROCS=4，负载器 GOMAXPROCS=2；不是严格相同 CPU 配额。
- 原生默认路径不配置 JS、鉴权、计费、外部观测、数据库或 tokenizer。JS 路径使用完整默认 context、默认资源预算与 isolated／inline 语义；max_instances=128，未关闭取消、预算或 VM 回收。
- 每项每轮重启独立网关、独立配置与 HOME，关闭日志；正式计时前暖机 0.5 秒。轮转／反转 Direct、before、after 顺序；无编译或其他自启动 benchmark 并行运行，未干预用户其他程序。
- 主测：10 个原生场景与 4 个 JS 场景，各 3 轮×3 秒；burst 每轮 6 秒、并发 1，其余并发 32。
- 独立确认：小 JSON 直通、短 SSE 直通、JS isolated SSE，各 5 轮×5 秒、并发 32。与主测分开保存，不跨批次混算中位数。
- 小／大请求 content 为 256 B／256 KiB，另有 envelope。短 SSE 为 32 个文本 delta；burst 为 20,000 个有编号文本 delta；paced 为每段目标间隔 10 ms。delta 不是模型 tokenizer token。
- JS request 钩子递增并检查 VM state、调用 restai:json.parse、改写标记字段并返回输入；上游捕获验证标记存在。JS SSE 钩子递增 state、改写每个事件 id；完整校验要求 36 个连续 id 与正确文本、usage、finish、[DONE]。二者都是可观察的实际钩子，不是空配置。
- 每次正式场景先完整校验响应与上游请求；计时请求执行轻量成功／JSON／SSE 完整性校验。所有计时组检查一次成功请求恰有一次上游调用、流模式不变，排除缓存／隐式重试／流聚合伪加速。
- Closed-loop 固定并发，耗时包含响应体读完及尾部 drain；没有 coordinated-omission 校正，不是最大可持续容量或生产 SLO。
- 表格为各轮指标的中位数；Δ=after 中位数 / before 中位数 - 1。p99 是各轮 p99 的中位数，不合并 histogram；comparison.json 另保留每轮配对 RPS 差异。
- CPU 为网关进程计时窗口 user+system／成功请求，不包含 mock／负载器；RSS 为 50 ms 采样的窗口峰值，再对轮次取中位数，不是泄漏／长期峰值测试。

正式共 **171 组计量、171 次完整语义检查、18,929,391 个成功请求（其中网关 8,376,220，其余 Direct）、0 个计时错误**。预检 12 组与暖机不计入这些总数。

## 原生主测（3 轮）

| 场景 | before RPS | after RPS | Δ | before p99 ms | after p99 ms |
| --- | ---: | ---: | ---: | ---: | ---: |
| 小 JSON 直通 | 42,567.7 | 37,613.1 | -11.64% | 2.619 | 3.085 |
| 小 JSON 跨协议 | 44,652.3 | 45,625.1 | +2.18% | 1.930 | 1.736 |
| 256 KiB JSON 直通 | 3,342.8 | 3,425.2 | +2.46% | 39.680 | 37.765 |
| 256 KiB JSON 跨协议 | 3,066.8 | 3,263.5 | +6.41% | 38.302 | 35.262 |
| 32 delta SSE 直通 | 37,899.6 | 33,682.1 | -11.13% | 2.989 | 3.348 |
| 32 delta SSE 跨协议 | 31,471.9 | 31,525.4 | +0.17% | 2.243 | 2.118 |
| 20,000 delta burst 直通 | 123.8 | 124.9 | +0.90% | 3.946 | 3.335 |
| 20,000 delta burst 跨协议 | 66.0 | 64.9 | -1.63% | 16.379 | 13.480 |
| 10 ms 定速 SSE 直通 | 87.5 | 87.7 | +0.25% | 381.194 | 378.643 |
| 10 ms 定速 SSE 跨协议 | 86.5 | 86.3 | -0.24% | 385.287 | 386.774 |

| 场景 | before RPS min–max | after RPS min–max | CPU before → after ms/请求 | RSS before → after MiB |
| --- | ---: | ---: | ---: | ---: |
| 小 JSON 直通 | 36,100.4–49,762.4 | 35,579.7–49,918.0 | 0.0373 → 0.0390 | 13.06 → 13.16 |
| 小 JSON 跨协议 | 32,035.8–48,691.5 | 35,419.7–49,007.9 | 0.0403 → 0.0405 | 12.98 → 13.22 |
| 256 KiB JSON 直通 | 2,556.9–3,549.2 | 2,095.3–3,607.4 | 0.1934 → 0.1838 | 62.27 → 67.31 |
| 256 KiB JSON 跨协议 | 2,545.0–3,270.6 | 2,751.1–3,293.3 | 0.3746 → 0.3779 | 75.09 → 77.52 |
| 32 delta SSE 直通 | 32,770.0–44,124.8 | 24,344.2–35,642.7 | 0.0417 → 0.0444 | 13.16 → 13.30 |
| 32 delta SSE 跨协议 | 30,404.9–31,776.3 | 30,436.6–31,908.3 | 0.0611 → 0.0607 | 13.42 → 13.41 |
| 20,000 delta burst 直通 | 105.1–125.1 | 122.9–127.0 | 1.3712 → 1.3492 | 11.83 → 11.55 |
| 20,000 delta burst 跨协议 | 63.5–67.6 | 64.1–66.9 | 9.4579 → 9.4935 | 10.86 → 11.45 |
| 10 ms 定速 SSE 直通 | 87.4–90.0 | 86.4–88.0 | 1.2873 → 1.2946 | 11.61 → 11.55 |
| 10 ms 定速 SSE 跨协议 | 85.7–87.7 | 85.3–87.3 | 1.4831 → 1.5061 | 11.64 → 11.52 |

## JS 主测（3 轮）

| 场景 | before RPS | after RPS | Δ | before p99 ms | after p99 ms |
| --- | ---: | ---: | ---: | ---: | ---: |
| JS 请求钩子 isolated | 11,770.1 | 11,657.6 | -0.96% | 7.104 | 7.117 |
| JS 请求钩子 inline | 7,281.0 | 7,332.7 | +0.71% | 6.343 | 7.879 |
| JS 逐事件 SSE isolated | 4,772.7 | 4,743.5 | -0.61% | 10.350 | 13.034 |
| JS 逐事件 SSE inline | 4,115.9 | 4,077.9 | -0.92% | 11.329 | 12.271 |

| 场景 | before RPS min–max | after RPS min–max | CPU before → after ms/请求 | RSS before → after MiB |
| --- | ---: | ---: | ---: | ---: |
| JS 请求钩子 isolated | 11,368.0–11,802.6 | 11,442.3–11,834.2 | 0.3916 → 0.3976 | 21.69 → 22.39 |
| JS 请求钩子 inline | 7,034.7–7,410.9 | 7,319.3–7,335.9 | 0.2724 → 0.2703 | 16.00 → 16.05 |
| JS 逐事件 SSE isolated | 4,614.0–4,994.4 | 4,623.7–4,868.3 | 0.9915 → 0.9846 | 23.97 → 23.88 |
| JS 逐事件 SSE inline | 4,082.2–4,118.2 | 4,054.8–4,110.0 | 0.4838 → 0.4848 | 16.55 → 16.48 |

## 原生独立确认（5 轮）

| 场景 | before RPS | after RPS | Δ | before p99 ms | after p99 ms |
| --- | ---: | ---: | ---: | ---: | ---: |
| 小 JSON 直通 | 53,610.2 | 51,323.9 | -4.26% | 1.337 | 1.417 |
| 32 delta SSE 直通 | 44,032.9 | 41,397.7 | -5.98% | 1.727 | 1.793 |

| 场景 | before RPS min–max | after RPS min–max | CPU before → after ms/请求 | RSS before → after MiB |
| --- | ---: | ---: | ---: | ---: |
| 小 JSON 直通 | 52,460.5–55,584.0 | 49,378.5–53,491.1 | 0.0353 → 0.0356 | 12.98 → 13.31 |
| 32 delta SSE 直通 | 42,333.1–45,613.3 | 39,816.9–46,344.6 | 0.0419 → 0.0436 | 13.03 → 13.23 |

## JS 独立确认（5 轮）

| 场景 | before RPS | after RPS | Δ | before p99 ms | after p99 ms |
| --- | ---: | ---: | ---: | ---: | ---: |
| JS 逐事件 SSE isolated | 4,585.0 | 4,678.9 | +2.05% | 13.120 | 10.975 |

| 场景 | before RPS min–max | after RPS min–max | CPU before → after ms/请求 | RSS before → after MiB |
| --- | ---: | ---: | ---: | ---: |
| JS 逐事件 SSE isolated | 4,246.0–4,706.4 | 4,600.7–4,908.5 | 1.0355 → 1.0337 | 24.33 → 24.34 |

## 产物与复核

- native.json／javascript.json 为主测；*-confirmation.json 为独立复测。各文件包含 Direct、逐轮数据、上游计数与完整语义检查结果。
- comparison.json／summary.csv 为派生对照，保留中位数差异及配对轮次差异；不选最好一轮。
- provenance.json、build-validation.json、两份 source-sha256 manifest、source-audit.json 记录构建及改动边界。源码、依赖文件清单、冻结二进制、实际配置／日志／响应／上游捕获保留于本机 target/gateway-rebenchmark-2026-10-23；target 被忽略，永久结果目录不包含二进制。
- 压测器的 17 项 Python 测试、Go fixture 测试和 Go vet 通过；两份实际被测 release 网关构建成功。本轮不重复声称执行了完整 Rust 回归。
- 基准前后 646 份当前源码哈希不变；两个冻结源码树与正式二进制哈希不变。未修改生产代码、依赖锁文件或用户备份。

### 原生主测复现命令

需要先准备两份已验证的独立二进制；结果输出请使用新路径，脚本拒绝覆盖 artifact 目录。

```sh
python3 -B scripts/benchmark_gateways.py \
  --bench target/gateway-rebenchmark-2026-10-23/bin/bench \
  --baseline target/gateway-rebenchmark-2026-10-23/bin/restai-before \
  --restai target/gateway-rebenchmark-2026-10-23/bin/restai-after \
  --concurrency 32 --rounds 3 --duration 3 --burst-duration 6 \
  --workers 2 --mock-workers 4 --loadgen-workers 2 \
  --output target/gateway-rebenchmark-repeat/native.json
```

本轮未测 TLS/H2/H3、跨机器压测、真实模型、慢客户端、开放到达率、持久化账务／观测或长期 RSS；也不是 moejs JS 引擎微基准，不能将这里的 HTTP RPS 与 hooks/s 直接比较。
