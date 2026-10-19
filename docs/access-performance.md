# Access v2 本机验证记录（2026-10-17）

## 可核对的构建来源

最终验证使用独立 `target/access-v2-verified`，避免其他基准工作区共用 `target/release`。日志保存于 `target/access-v2-verified/results`（工作区产物，不提交）。

- 平台：`macOS-27.0.1-arm64-arm-64bit-Mach-O`。
- Rust：`rustc 1.95.0 (59807616e 2026-04-14)`。
- CLI release SHA-256：`45fc51172b0b979dd787ab44a1532e5b3a11f91390dca1b0e2b5e7fa31327e77`（包含 journal 批次 ID checked 溢出保护与 stop/admission 原子封口修复）。
- 无真实 API/真实账户资金；仅本机 mock 与合成账本。

未取得可验证的改动前同源独立基线。原先保存的 before 实际已包含新模块，已标记无效；**不据此宣传加速比例、关闭功能回退小于 1% 或超过其他网关**。

## release 微基准

命令：

```sh
cargo test --offline --locked --target-dir target/access-v2-verified --release \
  -p restai-gateway-runtime --all-features \
  access::tests::hot_path_benchmark -- --ignored --nocapture
```

三轮分别独立启动进程，同一 Key/租户，无其他请求线程争用；每轮认证路径采样 100,000 次，资金路径预热 1,000 次后采样 20,000 次。价格为模拟值，模型输入上界 128、输出 cap 16、小文本请求。统计包含采样时钟开销，未做减法修饰；不强制 CPU affinity、未隔离宿主其他负载。

| 同步路径 | p50，三轮中位 | p95，三轮中位 | p99，三轮中位 |
| --- | ---: | ---: | ---: |
| API Key + 两维 GCRA + 模型授权/并发准入 | 292 ns | 334 ns | 375 ns |
| 再加文本能力扫描、本地资金预留、完成入队 | 958 ns | 1417 ns | 1667 ns |

本轮包含并发关闭修复后的最终源码。宿主未隔离，单轮值存在波动；每轮原始结果见上述 results 日志，不能将三轮中位视为生产 SLA。

第二项是无上游调用的**未发送 reservation 退款/完成入队**路径，不包含 SSE 解析、上游推理、最终费用证据、数据库/磁盘 ACK。功能测试另行覆盖真实 JSON/SSE final/unknown 计费。其成功准入延迟不含额度/队列未就绪时等待 1ms 后的重试。

包含后台 fsync 反压与重试的整个合成资金循环，三轮为 76076, 64500, 68918 次接受/秒，中位 68918 次/秒。这个数字只是本机 journal 的合成 admission/settlement 上限样本，**不是 HTTP RPS**，更不是单看约 1/µs 延迟得到的百万 QPS 账务承诺。

预热后的普通准入、funded 能力扫描/预留/入队通过 `allocation-counter` 的 0 allocation / 0 byte 断言；不包括 cold cache 建立、后台序列化、网络/codec/JS 内存。

## 验证范围

已执行 workspace all-features 回归（317 passed、2 ignored；ignored 微基准另行显式运行，崩溃 helper 由父用例执行）、45 项 Python 脚本测试、格式检查、严格全 targets Clippy、无 JS 构建、独立 WASM 编译及 normal dependency 边界检查。离线 CLI smoke 验证两个 worker、配置 check 无 secret/无账本副作用、JSON/SSE、真实 Key reload、精确费用、唯一操作 ID 和结算关闭。

功能/故障用例包括并发总量/分片总 burst 不乘 worker 数、跨线程 Drop、clone/reload 仍占额度、计费字段重复/未知能力拒绝、usage 缺失不补零、插件改账单不影响可信 debit、跨协议计量与大包 offload、writer 失败、持续 grant refill、UTC 周期隔离、停止与并发准入共享原子封口（含已通过前置检查的滞后调用）、实际子进程退出后旧 boot grant 不重发。

当前局限与实际配置见 `access.md`；未完成项目包括分布式 broker、JWT/external auth、durable_request、rolling TPM、自动对账/资金裁决和 journal compaction。不把微基准等同于这些生产能力。
