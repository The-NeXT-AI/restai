# 反向联邦固定长度响应稳定性复测

2026-12-30 · macOS 本机回环 · Rust 1.95.0 · Release 默认功能 · 基于 `cfb543a` 的工作区修复

[原测试](../README.md)的 80 个批次曾有 5 批 502、3 批响应截断。本次按原场景、顺序和时长复跑，**80 批全部通过**，共校验 576,759 轮交互。主测试关闭协议日志，按客户端状态与完整内容判定。下表其余行另开进程和诊断日志，单独统计。

| 验证项 | 通过批次 | 校验交互数 |
|---|---:|---:|
| [双数据连接，原四种部署组合](runs.csv) | 80/80 | 576,759 |
| [单数据连接，409 字节响应](tiny-one.csv) | 6/6 | 9,000 |
| [双数据连接，409 字节响应](tiny-two.csv) | 6/6 | 9,000 |
| [单数据连接，TLS 和 WSS 各连续两轮混合负载](mixed.csv) | 16/16 | 170,543 |
| [单数据连接，TLS 128 KiB 并发 8，每批 9 秒](big.csv) | 3/3 | 102,089 |
| [新中心配旧边缘，单数据连接，409 字节响应](legacy-tiny.csv) | 2/2 | 3,000 |
| [新中心配旧边缘，单数据连接，1 KiB 及 128 KiB](legacy-mixed.csv) | 6/6 | 76,222 |

共计 119 批，校验 946,613 轮交互。小响应测试每批串行请求 1,500 次。首次运行和补充日志边界后的复跑结果相同，表内仅计一次。旧版边缘为修复前本机已有的可执行文件，哈希与原报告的历史版本不同。

[诊断日志](diagnostics.txt)中的 BEGIN 和 END 标记就绪后至停进程前的区间，包括各场景预热。区间内未出现旧流 DATA、两种 GOAWAY 保护、容量拒绝或重连记录。启动时数据通道可能先于控制通道注册，引起初次重试。结束后脚本停止网关，可能出现 NO_ERROR、ConnectionReset 或 UnexpectedEof。只统计标记内的故障。混合测试将 Chat 并发开到 16 个流名额的上限，WS 后紧接的 Chat 批次也通过。此前单次容量拒绝没有足够证据唯一归因。

## 主测试完成率与延迟

每组四轮。吞吐与完整响应 p95 均取各轮指标的中位数，单位为轮/秒与毫秒。工作负载和部署方式沿用[原方法](../README.md#测试方法)。机器负载与执行时间不同，修复前失败的批次也缺少完整计时，表内只比较完成率。

| 部署 | 场景 | 修复前 | 修复后 | 本次吞吐 | 本次 p95 |
|---|---|---:|---:|---:|---:|
| cli-tls | 1 KiB 串行 | 4/4 | 4/4 | 3,006.4 | 0.475 |
| cli-tls | 1 KiB 并发 16 | 3/4 | 4/4 | 13,720.0 | 2.152 |
| cli-tls | 128 KiB 并发 8 | 1/4 | 4/4 | 3,106.4 | 4.518 |
| cli-tls | SSE 并发 16 | 4/4 | 4/4 | 100.5 | 160.895 |
| cli-tls | WS 并发 12 | 4/4 | 4/4 | 5,589.7 | 4.630 |
| cli-wss | 1 KiB 串行 | 4/4 | 4/4 | 2,558.4 | 0.768 |
| cli-wss | 1 KiB 并发 16 | 4/4 | 4/4 | 11,592.6 | 2.736 |
| cli-wss | 128 KiB 并发 8 | 4/4 | 4/4 | 1,629.2 | 8.633 |
| cli-wss | SSE 并发 16 | 4/4 | 4/4 | 99.8 | 168.622 |
| cli-wss | WS 并发 12 | 4/4 | 4/4 | 5,908.4 | 3.816 |
| inline-tls | 1 KiB 串行 | 4/4 | 4/4 | 3,340.3 | 0.506 |
| inline-tls | 1 KiB 并发 16 | 0/4 | 4/4 | 12,804.2 | 2.650 |
| inline-tls | 128 KiB 并发 8 | 4/4 | 4/4 | 2,477.0 | 6.335 |
| inline-tls | SSE 并发 16 | 4/4 | 4/4 | 101.1 | 159.610 |
| inline-tls | WS 并发 12 | 4/4 | 4/4 | 7,388.0 | 2.619 |
| inline-wss | 1 KiB 串行 | 4/4 | 4/4 | 3,328.1 | 0.506 |
| inline-wss | 1 KiB 并发 16 | 4/4 | 4/4 | 13,550.4 | 2.041 |
| inline-wss | 128 KiB 并发 8 | 4/4 | 4/4 | 2,744.1 | 4.532 |
| inline-wss | SSE 并发 16 | 4/4 | 4/4 | 100.0 | 164.803 |
| inline-wss | WS 并发 12 | 4/4 | 4/4 | 6,290.7 | 3.434 |

## 故障路径与修复

边缘对已知长度的透传响应使用 [raw_json](../../../../src/gateway_runtime/src/gateway/engine/body.rs)。旧实现交出最后一块时没有报告流结束，Hyper 在下一次轮询后再发送空 DATA 帧并设置 END_STREAM。中心按 Content-Length 交付正文后不再轮询，导致两种故障。

- 409 字节正文加一个未消费的空尾帧，在锁定的 h2 0.4.16 中会逐步耗尽小帧预算，触发 `too_many_data_frames`。双数据连接各完成 248 次，扣掉一次就绪请求，客户端看到连续 495 次成功后返回 503。
- 如果接收方先释放了尚未结束的流，尾帧到达时流状态可能已被清除。针对旧流的 STREAM_CLOSED 内部重置在单条连接上累积到上限后，会触发 `too_many_internal_resets`。同连接上尚未收到响应头的请求可能返回 502，已经在传输的响应可能截断。两种外层传输都走这段 HTTP/2 逻辑。

新边缘在最后一块非空正文上立即报告流结束。中心兼容旧边缘单独发尾帧的方式，只在反向隧道固定长度透传路径中等待上游结束，包括零长度响应。整个尾部共用一次 `body_timeout_secs` 期限。检查尾帧时只保留最后一块，无需缓存完整正文。超长、截断、错误和超时不能作为正常完成。交付最后一块时仍由该块保管请求生命周期，部分写入后取消不会被误计为成功。

HTTP/2 流结束后及时释放上游名额。WebSocket 中继结束后也会在执行关闭钩子和持久化结算前释放 CONNECT 名额。保留流量保护阈值、容量限制及派发后不重放的行为。池确实已满时，仍然可能收到 503。

## 可重复的检查

在仓库根目录运行。基准使用 macOS 的 `ps`、Python 3.10+、临时证书和本地模拟服务。不要与编译或其他压测同时运行。将 `OLD_EDGE` 设为可用的修复前网关的绝对路径，保存在当前构建目录之外。

```sh
cargo test --locked -p restai-gateway-runtime --features protocols,javascript --lib
cargo test --locked -p restai --test federation --test websocket --test gateway --test logging
# 可选，使用系统安装的 Codex CLI 和临时配置
cargo test --locked -p restai --test federation codex_cli_loopback -- --ignored
cargo build --release --locked -p restai --bin restai --example federation_bench
cd docs/benchmarks/federation
export BENCH_LOG=h2::proto::connection=debug,h2::proto::streams::streams=debug,restai_gateway_runtime::gateway::engine::federation::tunnel=debug
python3 run.py --tiny --rounds 3 --modes cli-tls cli-wss --data-connections 1 > new-tiny-one.csv 2> new-tiny-one.log
python3 run.py --tiny --rounds 3 --modes cli-tls cli-wss > new-tiny-two.csv 2> new-tiny-two.log
python3 run.py --tiny --rounds 1 --modes cli-tls cli-wss --data-connections 1 --edge-bin "$OLD_EDGE" > new-legacy-tiny.csv 2> new-legacy-tiny.log
python3 run.py --mixed-cycles 2 --rounds 1 --ms 1750 --modes cli-tls cli-wss --data-connections 1 > new-mixed.csv 2> new-mixed.log
python3 summarize.py new-mixed.csv --rounds 1 --cycles 2
python3 run.py --cases big --rounds 3 --ms 9000 --modes cli-tls --data-connections 1 > new-big.csv 2> new-big.log
python3 run.py --cases small big --rounds 1 --ms 2500 --modes cli-tls cli-wss --data-connections 1 --edge-bin "$OLD_EDGE" > new-legacy-mixed.csv 2> new-legacy-mixed.log
unset BENCH_LOG
python3 run.py --rounds 4 --ms 1500 > new-runs.csv 2> new-runs.log
python3 summarize.py new-runs.csv
```

每个 `trial` 启动新进程。一个 `trial` 内的所有 `cycle` 共用网关，场景间不主动重建隧道。用 `--mixed-cycles` 时跳过串行预热场景，依次运行小响应并发 16、大响应并发 8、SSE 并发 16、WebSocket 并发 12，再直接进入下一轮。每个场景仍保留 300 ms 预热。计时批次仅统计通过内容校验的交互，不含预热和就绪探测。压测脚本在任一批次失败或小响应遇到非 200 时返回非零退出码，汇总脚本只统计已完成的批次。

## 测试边界

测试覆盖本机回环上的 TLS 与 WSS，未覆盖跨机延迟、丢包、真实反向代理、模型提供商及长时间生产负载。未修改传输默认值。生产切换前仍建议在真实网络中做持续验证。

## 可执行文件 SHA-256

- 网关 `79e62ac862b5b2b36766b291cfeadf947d24ad00dcf2f5e04e5e035e5f3406cd`
- 基准工具 `5fa3d9efd82b446e2fdd8cc85d86c7d6231708442200ae6b262529e6a0488ee0`
- 旧版边缘 `4887a31e79c56f1ae812c8c73b83cccb83b503f62e0c571e50eb4363d982f5da`
