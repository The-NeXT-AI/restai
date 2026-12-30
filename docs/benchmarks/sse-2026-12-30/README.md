# SSE 跨协议转换优化 · 2026-12-30

## 定位与修改

[上次测试](../federation/retest-2026-12-30/README.md)发现从 Anthropic Messages 转为 OpenAI Chat 时，短流和长流的每请求 CPU 成本都高于 10 月 23 日。此次以优化前的 12 月 30 日构件为直接基线。

- [Anthropic 解码](../../../src/kernel/src/protocol/anthropic/stream.rs)中，JSON 只解析一次，但 [Ref::get](../../../src/kernel/src/codec/json/view.rs) 为保留最后一个同名字段，会遍历整个对象。普通文本增量原来在根对象上查找 12 次，包括错误、元数据、类型、恢复标记、索引和 delta。10 月后新增的 replayed、incomplete 和恢复令牌检查增加了扫描次数。现在一次遍历收集常用字段，遇到元数据时才额外校验长度。保留错误事件、恢复令牌、事件类型和内容块状态检查。
- [OpenAI 文本及工具参数编码](../../../src/kernel/src/protocol/openai/stream.rs)在默认开启 [obfuscation](../../../src/kernel/src/protocol/adapter.rs) 时，原来先生成完整 JSON，再申请缓冲区复制并填充。现在预留填充空间，在原 Vec 追加随机十六进制字段后再转 Bytes。随机生成逻辑、32 字节对齐和显式关闭选项均保留。未改变上游透传字节、计量逻辑或 SSE 批处理策略。

## 单个文本增量耗时

[测量代码](delta.rs)与[原始纳秒数据](micro.txt)。每项预热 1,000 次，七组各 200,000 次取中位数。优化前后各运行三遍，再取三次中位数。编码只测 OpenAI encode_text_into，转换测 Anthropic transcode_into 到 OpenAI 输出事件，均不含 HTTP 和 SSE 帧读写。

| 路径 | 优化前 ns | 优化后 ns | 耗时变化 |
|---|---:|---:|---:|
| 编码，默认填充 | 104 | 83 | −20.2% |
| 编码，关闭填充 | 54 | 50 | −7.4% |
| 转换，默认填充 | 428 | 296 | −30.8% |
| 转换，关闭填充 | 369 | 264 | −28.5% |

关闭填充后，编码差异仅 4 ns，完整转换仍减少 105 ns，主要收益来自解码。默认填充时编码减少 21 ns。两处修改一起构建，以上差值用于区分热点，不能精确分摊历史回退。

## HTTP 同机对照

[完整主测数据](opt.json)。先对每轮计算优化后相对优化前的百分比，再取五轮中位数，降低不同时段负载变化对比较的影响。CPU 仅统计网关进程。完整响应延迟包含读取响应体和尾部 drain。

| 场景 | 配对吞吐变化 | 配对 CPU/请求变化 | 配对 p99 变化 | CPU 降低轮数 |
|---|---:|---:|---:|---:|
| 32 个增量 SSE 转换 | +4.0% | −3.9% | −6.8% | 5/5 |
| 20,000 个增量 SSE 转换 | +14.3% | −17.6% | −19.3% | 5/5 |
| 32 个增量 SSE 直通 | +3.4% | +5.2% | −25.1% | 2/5 |
| 小 JSON 转换 | +5.7% | 约 0% | −16.8% | 3/5 |

为与[上轮报告](../federation/retest-2026-12-30/README.md)口径一致，下表另列先分别取五轮中位数再计算的变化。主测中短 SSE 直连模拟上游为 12,415–42,554 RPS，长 SSE 为 59.7–134.1 RPS。尤其长流，分开取中位数得出的 +78.0% 不能作为稳定加速比。逐轮 CPU 降幅在 14.4%–19.1% 之间，方向更一致。两个对照场景未走修改的代码，直通 CPU 上升仍需留意。

| 场景 | 优化前 RPS | 优化后 RPS | 吞吐变化 | 吞吐下降轮数 | p99 ms 旧 → 新 | CPU µs/次 旧 → 新 | CPU 变化 |
|---|---:|---:|---:|---:|---:|---:|---:|
| 小 JSON 跨协议 | 25696.3 | 26932.7 | +4.8% | 1/5 | 3.139 → 2.941 | 64.6 → 64.3 | -0.4% |
| 32 delta SSE 直通 | 16920.1 | 17874.3 | +5.6% | 2/5 | 8.348 → 6.264 | 61.9 → 65.5 | +5.8% |
| 32 delta SSE 跨协议 | 11100.8 | 14487.8 | +30.5% | 2/5 | 25.489 → 10.587 | 98.5 → 94.7 | -3.9% |
| 20,000 delta burst 跨协议 | 27.1 | 48.3 | +78.0% | 1/5 | 115.489 → 37.721 | 14506.0 → 11734.9 | -19.1% |

### 短 SSE 独立复测

[每轮延长到 5 秒，另跑五轮](sse-confirm.json)。配对中位数显示吞吐 −6.0%、每请求 CPU −4.5%、p99 −7.2%。分别取中位数时，吞吐 16,288 → 15,291 RPS，每请求 CPU 94.2 → 88.2 µs，p99 为 6.647 → 5.168 ms。十轮短 SSE 中九轮 CPU 降低，但仅五轮吞吐提高，尚不能确认短流吞吐改善或已恢复至 10 月水平。小 JSON 的历史差距仍未定位，本次生产修改只涉及流式事件。

## 验证与复现

内核 489 项、网关集成 86 项全部通过。[新增测试](../../../src/kernel/tests/protocol_audit.rs)覆盖文字与工具参数中的特殊字符、填充长度和关闭选项、尾部错误、恢复标记、重复字段与元数据长度。HTTP 两次共 75 组语义校验全部通过，优化版完成 1,256,522 个计时请求，优化前 1,232,327 个。计时错误为零，均验证上游调用次数和流模式。

本机 M1 Pro，macOS 27.2.1，Rust 1.95.0，Go 1.24.4。基于 d081606，优化前后都用以下命令构建，各自保存二进制。优化前 SHA-256 为 `fc464ae6498939d4fc48f6ad5b78de3b65a691f77d6dc24ba6ab78a913156125`，优化后为 `59c46a3b4381e43b77845dc530106aa390fb7f05067a7dfc5e30304615b64ee5`。本机模拟 HTTP/1.1 keep-alive，每轮轮换新旧版本与直连顺序。普通并发 32，长流并发 1。没有并行编译，未独占 CPU。微基准可在每个版本构建后用 rustc -O --edition 2024 链接对应的 restai_kernel 与 serde_json rlib 执行。

```sh
cargo build --release --locked -p restai --bin restai --example federation_bench
cargo test --locked -p restai-kernel
cargo test --locked -p restai --test gateway
# BEFORE 指向单独保存的优化前可执行文件
work=$(mktemp -d)
git archive 203a155 scripts/benchmark_gateways.py scripts/gateway_bench.go | tar -x -C "$work"
go build -o "$work/bench" "$work/scripts/gateway_bench.go"
run_comparison() {
  python3 "$work/scripts/benchmark_gateways.py" --bench "$work/bench" \
    --baseline "${BEFORE:?}" --restai target/release/restai --concurrency 32 \
    --mock-workers 4 --burst-duration 6 --rounds 5 "$@"
}
run_comparison --cases json_small_convert,sse_small_raw,sse_small_convert,sse_burst_convert --output "$work/opt.json"
run_comparison --cases sse_small_convert --duration 5 --output "$work/sse-confirm.json"
```
