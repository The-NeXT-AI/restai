# 实时跨协议与 WS 插件验证记录

日期：2026-10-21。机器平台、执行命令、测试计数、日志及源码 SHA256 见 [`websocket-conversion-validation.json`](websocket-conversion-validation.json)。本地原始日志位于 `target/ws-cross-2026-10-21/`；target 通常不提交。工作区本就含未提交修改，本次保留这些修改，不把 git HEAD 当作唯一可复现实验源码。

## 结果

| 实际执行 | 通过 | 失败 | 跳过 | 说明 |
| --- | ---: | ---: | ---: | --- |
| 完整 restai-kernel 测试 | 247 | 0 | 0 | 包含 20 项新实时转换测试和原有协议/计费测试 |
| gateway-runtime + protocols,javascript | 191 | 0 | 5 | 190 项 unit + 1 项 public API；跳过原有手动性能/崩溃子进程 helper |
| gateway-runtime protocols，无 JS，仅 websocket | 26 | 0 | 0 | 双跳转换、Rust hooks、资金/TPM 证据保持可用 |
| CLI websocket integration | 1 | 0 | 0 | 真实升级、连接容量及 shutdown |
| clippy，两个 crate + tests，-D warnings | 成功 | 0 | — | 无警告放行 |
| 零默认特性 / 仅 OpenAI / 仅 Gemini | 成功 | 0 | — | runtime 分别检查 |
| kernel wasm32-unknown-unknown | 成功 | 0 | — | 转换/重采样不依赖 Tokio/QuickJS/原生网络 |
| 共享实现/依赖边界 | 成功 | 0 | — | 未增加 native runtime 到 WASM 客户端图 |
| websocket-cross.toml 离线 --check | 有效 | 0 | — | 编译 JS exports，不连接供应商，不读取真实 key |

各行是不同 feature/命令的运行结果，存在相同测试的重复执行，**不能相加当作互不重复的用例总数**。test harness 的耗时是本机测试耗时，不是模型延迟、P99 或吞吐率。

## 直接验证的数据

### 两跳音频

真实本地 `客户端 → gateway → mock vendor` WS，而非只调用函数：

| 方向 | 客户端输入 | 供应商收到 | 供应商返回 | 客户端收到 |
| --- | --- | --- | --- | --- |
| OpenAI Realtime → Gemini Live | 80 个 G.711 μ-law 样本（8k，10ms） | 160 个 PCM16 样本（16k，320B） | 240 个 PCM16 样本（24k，480B） | 80 个 G.711 样本（80B） |
| Gemini Live → OpenAI Realtime | 160 个 PCM16 样本（16k，320B） | 240 个 PCM16 样本（24k，480B） | 240 个 PCM16 样本（24k，480B） | 相同 PCM 480B |

纯音频测试还验证：1/7/319/1024B 分片与整段处理逐字节一致；8/16/24/48k 的输出样本数；回合末半个 PCM 样本明确报错；G.711 silence/正负量化往返；24→16k 的 DC 保持与 11k 高频抑制。它们不是主观音质 MOS、真实语音识别质量或供应商声学认证。

### 按实际供应商价格结算

以下是**合成测试价格**，不是市场报价；peta 为 `10^-15` 币种单位。

| 客户端 → 实际上游 | 原始可信用量 | 期望/实际 charge_peta | 结果 |
| --- | --- | ---: | --- |
| OpenAI Realtime → Gemini Live | 输入 audio=10，输出 audio=5；先收到输出=2 的周期快照，后收到最终=5 | 160000000000 | final；快照不累加 |
| Gemini Live → OpenAI Realtime | 输入 text=10/audio=20；缓存 text=4/audio=1；输出 text=3/audio=4 | 241300000000 | final；不按普通文本价误算音频 |
| 原生 OpenAI Realtime + 改写插件 | 插件把客户端展示的 usage 改成 total_tokens=0 | 241300000000 | 仍按原始证据 final |
| 两种跨协议方向，供应商提前 EOF | 已派发但无最终用量 | 不释放原保守冻结 | unknown |

合成费率为 text 输入 2、缓存 0.2、输出 4；audio 输入 8、缓存 0.5、输出 16（每百万 token）。OpenAI/Google 上游凭据头、固定模型查询和实际 policy 协议在真实双跳握手中断言；客户端 Cookie/Authorization 不会直通给其他供应商。

### WS 插件

- Rust：三种 WS 协议的 open → client/upstream messages → reverse close → reverse finish；HTTP hook 不误触发；open 拒绝不拨号。
- JS：WS-only exports 可安装，在三种 WS 协议运行；同连接 state/模块局部变量连续、不同连接从初始状态开始。
- JS drop/replace/expand/undefined keep；异常、未结束 Promise 及取消后 VM/实例 slot 释放。
- 多级插件累计超出 64 条/总字节界限、非对象返回失败关闭；跨协议控制/usage 不得被删除、修改或注入。

## 与 Respan 对标的当前边界

参考的是此前已缓存的公开源码提交 `7cf775d0ac22efcee7bcbabb1a9e72245824ad95` 中 `crates/formats/realtime-ws/README.md`，不是声明检查了未来或最新 master，也未复制其音频实现。

| 能力 | 本次状态 |
| --- | --- |
| OpenAI Realtime ↔ Gemini Live 文本、基础实时音频 | 已实现并测试 |
| PCM 重采样、G.711 μ-law/A-law | 已实现并测试 |
| 普通函数声明、调用、参数与结果 | 已实现；资金/TPM Gemini 不开放工具；并行结果同批返回 |
| 两个方向的 WS filters / 握手拒绝 | Rust + JavaScript，支持三种原生协议 |
| 自动 VAD、抢占式插话、自动重连/恢复 | **未对齐**；跨协议拒绝，不静默丢参数 |
| voice 选择、图片/视频、复杂历史编辑与新厂商扩展 | **未对齐**；保留原生路由兜底 |
| Gemini 取消 | 抑制客户端输出并继续等待真实终态，不声称立即取消供应商计算/收费 |
| 多轮 Gemini 资金模式 | 仍限制单生成，避免假设周期 usage 为单轮增量 |
| Responses WS ↔ 语音协议 | 明确不提供；Responses 使用原生 WS + plugins |

[原 Respan benchmark](respan-benchmark.md) 对应旧实验快照，**没有被改写或混入本次实现结果**。本次未运行两项目 WS 性能 benchmark，不能据这些测试声称延迟/吞吐/内存优于 Respan；也没有新的跨项目 P50/P95/P99 数据。

## 官方资料与上线前限制

已有官方 HTML 抓取记录保留在 [`websocket-protocol-sources.json`](websocket-protocol-sources.json)。本次再次读取 OpenAI HTML 遇到 403、Google HTML 超时；使用公开官方 SDK 的带 blob SHA 源码交叉核对 OpenAI audio.done 和 Google Live 消息/转换字段，新的来源哈希记录在同文件 `conversion_review`。不声称失败的页面已重新读取成功。

没有使用 API Key，没有调用真实付费模型。这里是**实现 + 本地合成协议/网络/财务回归验证**，不是 OpenAI/Google 生产协议认证、真实账单核销或音质认证。上线前仍需用授权测试账户核对目标模型字段、真实音频往返和最终 usage/发票；不能把自动 VAD/语音中断/恢复等未实现特性当作完整对标完成。
