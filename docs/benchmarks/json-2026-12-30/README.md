# 小 JSON 跨协议转换复测 · 2026-12-30

## 测试对象

OpenAI Chat 请求经 RestAI 转为 Anthropic Messages，模拟上游返回普通文本，再转回 OpenAI Chat。请求含一条 256 字节用户消息、max_tokens=32768、stream=false，响应含文本和用量。使用 Apple M1 Pro、macOS 27.2.1、Rust 1.95.0、Go 1.24.4。本机回环 HTTP/1.1 keep-alive，网关 2 worker，压测并发 32，模拟上游和客户端 GOMAXPROCS 分别为 4 和 2。每一组先独立校验上游请求与响应，预热 0.5 秒，计时 3 秒。

三个构件和直连模拟上游轮换，每四轮内各占一次每个位置。直连访问 OpenAI 模拟接口，不经过网关。默认功能 Release 构建，测试时没有同时构建或启动其他压测。未独占机器，不代表外部模型或生产容量。

| 构件 | SHA-256 |
|---|---|
| 10 月 23 日提交 203a155 重建 | `fa0be36c6a392c8cf56f75c09dcf2067d1dd93eabb1008b3a6542a5ee13f2166` |
| 优化前，含[上一轮 SSE 修改](../sse-2026-12-30/README.md) | `59c46a3b4381e43b77845dc530106aa390fb7f05067a7dfc5e30304615b64ee5` |
| 本次优化后 | `ef86a7be4bcd37c5a945ed97226fb1eeab57feaca7ca76dc8de582f5ca3f2903` |

## 具体开销

10 月版本已有协议转换。后来默认的兼容模式会将请求解析为可修改的 JSON 对象，经过字段调整、历史消息处理、上限归一化，再生成中间请求。即使只有普通文本，也会逐一查找许多不存在的选项。另有 JSON 树复制与响应标记查找的开销。下表比较修改前后两个 12 月构件，避免将原本就存在的开销全部归因于某次提交。

| 微基准 | 优化前 ns | 优化后 ns | 变化 |
|---|---:|---:|---:|
| 请求解码，含兼容处理 | 2501 | 1029 | −58.9% |
| 其中仅兼容计划准备 | 717 | 56 | −92.2% |
| 请求解码，严格模式对照 | 1003 | 1012 | +0.9% |
| Anthropic 请求编码含序列化 | 1073 | 687 | −36.0% |
| 上游响应兼容标记查找 | 271 | 60 | −77.9% |
| Anthropic 响应解码 | 557 | 512 | −8.1% |
| OpenAI 响应编码含序列化 | 1266 | 1098 | −13.3% |

[分阶段代码](stages.rs)和[原始测量](json-stages.txt)。每项预热 500 次，七组各 20,000 次取中位数，每个构件测三遍再取中位数。兼容计划准备已包含在请求解码内。阶段计时不含调度、HTTP 收发和网关生命周期。

- [兼容处理](../../../src/kernel/src/protocol/compatibility/request.rs)对无需改写的普通 Chat 文本请求直接返回空计划。[字段检查](../../../src/kernel/src/protocol/request_support.rs)要求明确的根字段、有效角色和纯文本消息。扩展字段、多种限额、工具、结构化历史走完整流程。下游模型适配仍执行。
- [解码](../../../src/kernel/src/protocol/openai/request.rs)直接移动已拥有的文本，保留采样参数、流式标志和消息校验。[请求编码](../../../src/kernel/src/protocol/anthropic/request.rs)与[响应编码](../../../src/kernel/src/protocol/openai/response.rs)直接移动已构造的数组和对象，避免用 json! 再次复制整棵子树。
- [响应兼容](../../../src/kernel/src/protocol/compatibility.rs)重用固定搜索模式，仍对相同标记执行完整规范化。[响应解码](../../../src/kernel/src/protocol/anthropic/response.rs)移除 id 和 model 的重复读取和分配。

## 10 月历史记录与本次同机主测

并发 32。各列先求每轮指标，再分别取中位数。CPU 为网关 user + system 微秒/成功请求，直连为同期绕过网关的模拟服务。历史数据来自 [10 月归档说明](../federation/retest-2026-12-30/README.md)所列的 17 日 HTTP、21 日 formal、23 日 native after。三次历史主测各三轮，12 月同机主测八轮。10 月 23 日重建版基于当日提交，历史归档来自当时工作区，详见上轮记录。

| 小 JSON 转换 | 网关 RPS | p99 ms | CPU µs/次 | 直连 RPS |
|---|---:|---:|---:|---:|
| 10-17 历史 | 33,372 | 1.661 | 56.62 | 67,839 |
| 10-21 历史 | 18,735 | 5.271 | 73.30 | 49,919 |
| 10-23 历史 | 45,625 | 1.736 | 40.47 | 90,409 |
| 10-23 重建，同机 | 24,356 | 4.157 | 60.74 | 48,173 |
| 优化前，同机 | 24,684 | 3.615 | 63.68 | 48,173 |
| 优化后，同机 | 21,096 | 6.151 | 62.84 | 48,173 |

[主测原始数据](jcomp.json)。10 月 23 日历史直连比本次明显更快，重建旧版也未复现当时吞吐。跨日期结果只作参考。主测的一分钟负载均值采样为 75.4–134.2，直连 28,970–54,230 RPS。负载均值不是 CPU 使用率。

[四轮小 JSON 直通对照](jraw.json)不需要跨协议转换。优化前、优化后、10 月重建版中位数分别为 27,233、22,855、23,650 RPS。逐轮配对，优化后相对优化前吞吐 −8.0%、CPU −1.2%、p99 +24.8%。相同方向的波动也出现在未走转换代码的路径，无法凭单批结果判定原因。

## 复测和配对变化

[独立复测](jconfirm.json)仅将每轮计时延长至 5 秒，另跑八轮。直连中位数 52,383 RPS，一分钟负载均值采样为 96.5–219.4。

| 5 秒复测 | RPS | p99 ms | CPU µs/次 |
|---|---:|---:|---:|
| 10 月 23 日重建 | 19,442 | 5.795 | 63.24 |
| 优化前 | 19,796 | 5.837 | 65.82 |
| 优化后 | 21,263 | 6.375 | 63.74 |

下表在每轮内先计算优化后相对基准的百分比，再对变化取中位数。由于机器负载在测试中变化，这与分开求中位数再相除可能方向不同。例如 5 秒复测中，优化版对 10 月重建版前五轮吞吐全部更低，后三轮全部更高。配对中位数为 −14.3%，分开取中位数后相除为 +9.4%。

| 优化后相对基准 | 吞吐变化 | CPU/请求变化 | p99 变化 |
|---|---:|---:|---:|
| 3 秒，对优化前 | −9.4% | −2.9% | +25.7% |
| 3 秒，对 10 月重建 | −10.9% | +3.4% | +32.0% |
| 5 秒，对优化前 | +1.3% | −7.0% | +30.0% |
| 5 秒，对 10 月重建 | −14.3% | +3.2% | +60.5% |
| 常驻交替，对优化前 | −1.0% | −4.8% | +4.2% |
| 常驻交替，对 10 月重建 | −5.6% | +2.6% | +5.9% |

### 常驻进程交替验证

[交替脚本](interleave.py)让三个网关常驻，共用同一模拟上游，始终一次只压一个版本。各预热 0.5 秒后，轮换所有六种排列各四次，共 24 轮，每次 0.8 秒。缩短版本间隔减少了跨时段干扰，短窗口自身也更容易受偶发延迟影响。[原始数据](inter.json)保留所有轮次。

| 常驻进程 | RPS | p99 ms | CPU µs/次 |
|---|---:|---:|---:|
| 10 月 23 日重建 | 26,691 | 2.840 | 58.67 |
| 优化前 | 25,362 | 3.101 | 63.19 |
| 优化后 | 25,731 | 2.940 | 60.36 |

**结论**　优化版对优化前在 24 轮中有 22 轮每请求 CPU 更低，但吞吐仅 11 轮更高。对 10 月重建版仍有 22 轮 CPU 更高。三批转换测试合计 40 轮，其中 35 轮比优化前 CPU 更低。优化版完成 1,804,530 次转换请求，计时错误为零，均核对上游调用和非流式模式。降低 CPU 成本的效果较一致，尚未证明吞吐提升。三批配对 p99 均上升，仍有尾延迟风险。不能认定已恢复到 10 月水平。后续应在独占机器上分离网关排队、上游等待和响应写回时间，进一步定位剩余差异。

## 校验与复现

[新增回归测试](../../../src/kernel/tests/loose_conversion.rs)对比已有借用解码器与新路径的中间结构和上游请求，覆盖转义、采样参数、错误类型输入、多重 token 上限和未知字段。491 项内核测试、86 项网关集成测试通过。HTTP 主测与复测使用历史 Go 负载器和 Python 驱动，[补丁](three.patch)只增加同配置的 10 月版本并平衡测试顺序。原始记录中 restai 指优化后，restai_before 指优化前，october 指 10 月重建。

在仓库根目录执行，BEFORE 和 OCTOBER 分别指向先前留存的 SSE 优化版和 10 月版可执行文件。10 月版构建步骤见[历史复测](../federation/retest-2026-12-30/README.md)。微基准在前后两个版本各自构建后用 rustc --edition 2024 -O 编译 stages.rs，链接对应的 restai_kernel 和 bytes rlib。

```sh
set -e
cargo build --release --locked -p restai --bin restai --example federation_bench
cargo test --locked -p restai-kernel
cargo test --locked -p restai --test gateway
work=$(mktemp -d)
report="$PWD/docs/benchmarks/json-2026-12-30"
git archive 203a155 scripts/benchmark_gateways.py scripts/gateway_bench.go | tar -x -C "$work"
(cd "$work" && patch -p1 < "$report/three.patch")
go build -o "$work/bench" "$work/scripts/gateway_bench.go"
compare_json() {
  python3 "$work/scripts/benchmark_gateways.py" --bench "$work/bench" \
    --restai target/release/restai --baseline "${BEFORE:?}" --october "${OCTOBER:?}" \
    --concurrency 32 --mock-workers 4 --burst-duration 6 "$@"
}
compare_json --cases json_small_convert --rounds 8 --duration 3 --output "$work/jcomp.json"
compare_json --cases json_small_raw --rounds 4 --duration 3 --output "$work/jraw.json"
compare_json --cases json_small_convert --rounds 8 --duration 5 --output "$work/jconfirm.json"
PYTHONPATH="$work/scripts" python3 "$report/interleave.py" "$work/bench" "$OCTOBER" "$BEFORE" target/release/restai "$work/inter.json"
```
